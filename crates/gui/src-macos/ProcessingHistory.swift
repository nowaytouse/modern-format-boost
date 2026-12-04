import AppKit
import CryptoKit
import Foundation
import SQLite3
import Darwin
import CoreFoundation
import UniformTypeIdentifiers

enum HistoryLayout {
    static let margin: CGFloat = 16
    static let spacing: CGFloat = 10
    static let rowHeight: CGFloat = 28
    static let buttonSize: CGFloat = 28
    static let bodyFont = NSFont.systemFont(ofSize: NSFont.systemFontSize)
    static let smallFont = NSFont.systemFont(ofSize: NSFont.smallSystemFontSize)
    static let detailFont = NSFont.monospacedSystemFont(ofSize: NSFont.smallSystemFontSize, weight: .regular)
}

// Older VID workers reported their counts under the physical image executable.
func singleFastCountKey(videoStrategy: Bool, imageActive: Bool, videoActive: Bool) -> String? {
    if imageActive && !videoActive { return "img" }
    if videoStrategy && videoActive && !imageActive { return "vid" }
    return nil
}

private struct HistoryContext: Decodable, Equatable {
    let schema_version: Int
    let inputs: [String]
    let output: String?
    let backup: String?
    let mode: String
    var fastVideo: Bool { ["fast-vid-gif", "fast-vid-hevc-mov", "fast-vid-apple-vid", "fast-vid-distribution-vid"].contains(mode) }
    var checkpointedMedia: Bool { mode == "fast-img" || (["fast-vid-gif", "fast-vid-hevc-mov", "fast-vid-apple-vid"].contains(mode) && shortest_path && !in_place) }

    func matches(strategy: String) -> Bool {
        if mode == "fast-vid-apple-vid" { return checkpointedMedia && strategy == "apple-vid" }
        if mode == "fast-vid-gif" { return checkpointedMedia && strategy == "gif" }
        if mode == "fast-vid-hevc-mov" { return checkpointedMedia && strategy == "hevc-mov" }
        return mode == "fast-img" && ["jxl", "avif"].contains(strategy)
    }

    let dry_run: Bool
    let in_place: Bool
    let shortest_path: Bool
    let version: String?
    let retry: Bool?
    let resume: Bool?
    let no_resume: Bool?
    let output_sequence: Int64?
    let run_id: String?
}

func validHistoryIdentity(_ value: String) -> Bool {
    !value.isEmpty && value.utf8.count <= 256 && value.utf8.allSatisfy { (33...126).contains($0) }
}

private enum HistoryFileFailureError: Error { case invalid }

struct HistoryFileFailure: Codable, Hashable {
    enum ContentFormat: String, Codable {
        case jpeg, png, heic, heif, avif, webp, gif, bmp, jxl, tiff, qoi, jp2, ico, exr, flif, psd, pnm, dds, mp4, mov, mkv, webm

        var label: String {
            switch self {
            case .webp: "WebP"
            case .webm: "WebM"
            case .jp2: "JPEG 2000"
            default: rawValue.uppercased()
            }
        }
    }

    enum Phase: String, Codable {
        case admission
        case encodeOrPublish = "encode_or_publish"
        case localVerification = "local_verification"
        case photosImport = "photos_import"
        case metadataPreparation = "metadata_preparation"
        case sourceCleanup = "source_cleanup"

        var label: String { localized("history.file_failure.phase.\(rawValue)") }
    }

    let schema_version: Int
    let pipeline: String
    let source_path: String
    let absolute_path: String?
    let message: String
    let run_id: String
    let invocation_id: String
    let reason_code: String?
    var failure_phase: Phase? = nil
    var detected_format: ContentFormat? = nil
    // SQLite output position is evidence about the record, not a worker-reported field.
    var outputSequence: Int64? = nil

    private enum CodingKeys: String, CodingKey {
        case schema_version, pipeline, source_path, absolute_path, message, run_id, invocation_id
        case reason_code, failure_phase, detected_format
    }

    var retryGuidance: String {
        if failure_phase == .encodeOrPublish, detected_format == .jpeg, reason_code == "jpeg_missing_eoi" {
            return localized("history.file_failure.retry.incomplete_jpeg")
        }
        return localized("history.file_failure.retry.unknown")
    }

    var userReason: String {
        switch reason_code {
        case "jpeg_lossless_encode_unavailable": localized("history.file_failure.reason.jpeg_lossless_encode_unavailable")
        case "jpeg_missing_eoi": localized("history.file_failure.reason.jpeg_missing_eoi")
        case "cleanup_input_changed": localized("history.file_failure.reason.cleanup_input_changed")
        case "cleanup_inspection_failed": localized("history.file_failure.reason.cleanup_inspection_failed")
        case "cleanup_journal_failed": localized("history.file_failure.reason.cleanup_journal_failed")
        case "cleanup_companion_failed": localized("history.file_failure.reason.cleanup_companion_failed")
        case "cleanup_source_failed": localized("history.file_failure.reason.cleanup_source_failed")
        case "cleanup_photos_custody_failed": localized("history.file_failure.reason.cleanup_photos_custody_failed")
        case "original_aae_unverified": localized("history.file_failure.reason.original_aae_unverified")
        case "original_xmp_discovery_failed": localized("history.file_failure.reason.original_xmp_discovery_failed")
        case "original_xmp_preparation_failed": localized("history.file_failure.reason.original_xmp_preparation_failed")
        default: message + (reason_code.map { " [\($0)]" } ?? "")
        }
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.schema_version == rhs.schema_version && lhs.pipeline == rhs.pipeline
            && lhs.run_id == rhs.run_id && lhs.invocation_id == rhs.invocation_id
            && lhs.reason_code == rhs.reason_code && lhs.failure_phase == rhs.failure_phase && lhs.detected_format == rhs.detected_format
            && lhs.source_path.utf8.elementsEqual(rhs.source_path.utf8)
            && lhs.absolute_path.map { Data($0.utf8) } == rhs.absolute_path.map { Data($0.utf8) }
            && lhs.message.utf8.elementsEqual(rhs.message.utf8)
    }

    func hash(into hasher: inout Hasher) {
        hasher.combine(schema_version); hasher.combine(pipeline)
        hasher.combine(run_id); hasher.combine(invocation_id); hasher.combine(reason_code)
        hasher.combine(failure_phase); hasher.combine(detected_format)
        hasher.combine(Data(source_path.utf8)); hasher.combine(absolute_path.map { Data($0.utf8) })
        hasher.combine(Data(message.utf8))
    }

    static let prefix = "MFB_FILE_FAILURE="

    static func decode(_ line: String) throws -> Self? {
        guard line.hasPrefix(prefix) else { return nil }
        let data = Data(line.dropFirst(prefix.count).utf8)
        guard data.count <= 64 * 1024 - prefix.utf8.count - 1 else { throw HistoryFileFailureError.invalid }
        guard let fields = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              Set(fields.keys).isSubset(of: ["schema_version", "pipeline", "source_path", "absolute_path", "message", "run_id", "invocation_id", "reason_code", "failure_phase", "detected_format"])
        else { throw HistoryFileFailureError.invalid }
        let value = try JSONDecoder().decode(Self.self, from: data)
        guard value.schema_version == 1, ["img", "vid"].contains(value.pipeline),
              validHistoryIdentity(value.run_id), validHistoryIdentity(value.invocation_id),
              !value.source_path.isEmpty, !value.source_path.contains("\0"),
              !value.message.isEmpty, !value.message.contains("\0"),
              value.absolute_path.map({ $0.hasPrefix("/") && !$0.contains("\0") }) ?? true,
              value.reason_code.map(validHistoryIdentity) ?? true else { throw HistoryFileFailureError.invalid }
        return value
    }

    fileprivate static func parse(_ line: String, context: HistoryContext, invocations: [HistoryInvocation], pipeline: String) throws -> Self? {
        guard let value = try decode(line) else { return nil }
        guard value.pipeline == pipeline.lowercased(), value.run_id == context.run_id,
              invocations.contains(where: { $0.invocation_id == value.invocation_id && $0.pipeline == value.pipeline && $0.run_id == value.run_id })
        else { throw HistoryFileFailureError.invalid }
        return value
    }
}

private struct HistoryMedia: Decodable, Equatable {
    let active: Bool
    let succeeded: Int?
    let skipped: Int?
    let ignored: Int?
    let failed: Int?
    let unprocessed: Int?
    var exit_code: Int?

    var valid: Bool {
        if !active {
            return [succeeded, skipped, ignored, failed, unprocessed, exit_code].allSatisfy { $0 == nil }
        }
        let values = [succeeded, skipped, ignored, failed, unprocessed, exit_code].compactMap { $0 }
        guard values.allSatisfy({ $0 >= 0 }) else { return false }
        var total = 0
        for value in [succeeded, skipped, ignored, failed, unprocessed].compactMap({ $0 }) {
            let sum = total.addingReportingOverflow(value)
            guard !sum.overflow else { return false }
            total = sum.partialValue
        }
        return true
    }

    var complete: Bool { !active || [succeeded, skipped, ignored, failed, unprocessed, exit_code].allSatisfy { $0 != nil } }
}

private struct HistorySummary: Decodable, Equatable {
    struct Integrity: Decodable, Equatable {
        let state: String?
        let issue_count: Int?
    }
    struct Size: Decodable, Equatable {
        let scope: String
        let input_bytes: UInt64?
        let output_bytes: UInt64?

        var valid: Bool {
            (scope == "converted_this_run"
                || (scope == "fast_img_converted_this_run" && (input_bytes != nil || output_bytes != nil)))
                && [input_bytes, output_bytes].compactMap { $0 }.allSatisfy { $0 <= UInt64(Int64.max) }
        }

        var scopeKey: String {
            scope == "converted_this_run" ? "history.space.converted_scope" : "history.space.scope"
        }
    }
    let schema_version: Int
    let count_scope: String
    var img: HistoryMedia
    var vid: HistoryMedia
    let integrity: Integrity
    let failed_files: [String]
    let skipped_files: [String]
    var size: Size?
    var sizeInvalid: Bool

    private enum CodingKeys: String, CodingKey {
        case schema_version, count_scope, img, vid, integrity, failed_files, skipped_files, size, size_invalid
    }

    init(schema_version: Int, count_scope: String, img: HistoryMedia, vid: HistoryMedia,
         integrity: Integrity, failed_files: [String], skipped_files: [String]) {
        self.schema_version = schema_version
        self.count_scope = count_scope
        self.img = img
        self.vid = vid
        self.integrity = integrity
        self.failed_files = failed_files
        self.skipped_files = skipped_files
        size = nil
        sizeInvalid = false
    }

    init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        schema_version = try values.decode(Int.self, forKey: .schema_version)
        count_scope = try values.decode(String.self, forKey: .count_scope)
        img = try values.decode(HistoryMedia.self, forKey: .img)
        vid = try values.decode(HistoryMedia.self, forKey: .vid)
        integrity = try values.decode(Integrity.self, forKey: .integrity)
        failed_files = try values.decode([String].self, forKey: .failed_files)
        skipped_files = try values.decode([String].self, forKey: .skipped_files)
        size = nil
        sizeInvalid = values.contains(.size_invalid) ? ((try? values.decode(Bool.self, forKey: .size_invalid)) ?? true) : false
        guard !sizeInvalid else { return }
        if values.contains(.size), try !values.decodeNil(forKey: .size) {
            let candidate = try? values.decode(Size.self, forKey: .size)
            if let candidate, candidate.valid,
               (candidate.scope == "converted_this_run" ? (img.active || vid.active) : img.active) {
                size = candidate
            } else {
                sizeInvalid = true
            }
        }
    }

    var valid: Bool {
        guard schema_version == 1, count_scope == "processor_outcomes", img.valid, vid.valid,
              integrity.issue_count.map({ $0 >= 0 }) ?? true else { return false }
        for pair in [(img.succeeded, vid.succeeded), (img.skipped, vid.skipped),
                     (img.ignored, vid.ignored), (img.failed, vid.failed), (img.unprocessed, vid.unprocessed)] {
            if let left = pair.0, let right = pair.1, left.addingReportingOverflow(right).overflow { return false }
        }
        return true
    }

    func sameOutcomes(as other: HistorySummary) -> Bool {
        schema_version == other.schema_version && count_scope == other.count_scope
            && img == other.img && vid == other.vid && integrity == other.integrity
            && failed_files == other.failed_files && skipped_files == other.skipped_files
    }
}

enum IndependentVerificationUnavailable: String, Decodable, CaseIterable {
    case startup, directoryPair = "directory_pair", uncachedVerification = "uncached_verification"
    case checkpoint, photosCustody = "photos_custody", report, verification

    var label: String { localized("result.independent_verification.\(rawValue)") }
}

private struct HistoryFinished: Decodable, Equatable {
    let schema_version: Int
    let outcome: String
    let error: String?
    let output_sequence: Int64?
    let completed_with_file_errors: Bool?
    let photos_quarantine_blocked: Int?
    var verification_unavailable: IndependentVerificationUnavailable? = nil
}

func isLowercaseHexDigest(_ value: String) -> Bool {
    value.utf8.count == 64 && value.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
}

struct FastImgFailedRetryAvailable: Decodable, Equatable {
    static let prefix = "MFB_FAST_IMG_FAILED_RETRY_AVAILABLE="
    let schemaVersion: Int
    let sourceDirectory: String
    let parentWorkingCopy: String
    let parentTaskKey: String
    let failedCount: Int
    let strategy: String
    let existingChildComplete: Bool
    let existingChildWorkingCopy: String?

    static func path(_ value: String) -> Bool {
        value.hasPrefix("/") && !value.utf8.contains(0)
            && URL(fileURLWithPath: value).standardizedFileURL.path == value && value != "/"
    }
    static func decode(_ line: String) throws -> Self? {
        guard line.hasPrefix(prefix) else { return nil }
        let data = Data(line.dropFirst(prefix.count).utf8)
        guard data.count <= 16_384,
              let object = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              Set(object.keys) == Set(["schema_version", "source_directory", "parent_working_copy", "parent_task_key", "failed_count", "strategy",
                "existing_child_complete", "existing_child_working_copy"])
        else { throw HostError(message: localized("retry.invalid")) }
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        let value = try decoder.decode(Self.self, from: data)
        guard value.schemaVersion == 1, value.failedCount > 0, isLowercaseHexDigest(value.parentTaskKey),
              path(value.sourceDirectory), path(value.parentWorkingCopy), ["jxl", "avif", "gif", "hevc-mov", "apple-vid"].contains(value.strategy),
              value.existingChildWorkingCopy.map(path) ?? !value.existingChildComplete,
              value.existingChildWorkingCopy != value.parentWorkingCopy
        else { throw HostError(message: localized("retry.invalid")) }
        return value
    }
}

struct FastImgRetryReference: Decodable, Equatable {
    struct DeliveryIntent: Decodable, Equatable {
        let kind: String
        let libraryPath: String?
        let namingPolicy: String?
    }
    struct ChildSnapshot: Decodable, Equatable {
        let snapshotBlake3: String
        let revision: Int64
        let manifestBlake3: String
        let taskKey: String
        let primaryCleanupBlake3: String?
        let tier2CleanupBlake3: String?

        var valid: Bool {
            revision >= 0 && [snapshotBlake3, manifestBlake3, taskKey].allSatisfy(isLowercaseHexDigest)
                && [primaryCleanupBlake3, tier2CleanupBlake3].compactMap { $0 }.allSatisfy(isLowercaseHexDigest)
        }
    }
    struct FinishEvidence: Decodable, Equatable {
        let schema: Int
        let taskKey: String
        let requestKey: String
        let manifestBlake3: String
        let verifiedSnapshotBlake3: String
        let verifiedPrimaryCleanupBlake3: String?
        let verifiedTier2CleanupBlake3: String?
        let verifiedRevision: Int64
        let verifiedStage: String
        let verifiedTier2InProgress: Bool
        let verifiedError: String?
        let sourceRootObservation: String
        let verifiedOutputCount: UInt64
        let verifiedPrimaryPhotosCount: UInt64
        let verifiedOriginalPhotosCount: UInt64
        let observedAt: String

        func matches(_ reference: FastImgRetryReference) -> Bool {
            guard let before = reference.childSnapshotBefore, before.valid,
                  schema == 1, taskKey == before.taskKey, requestKey == reference.requestKey,
                  manifestBlake3 == before.manifestBlake3, verifiedSnapshotBlake3 == before.snapshotBlake3,
                  verifiedPrimaryCleanupBlake3 == before.primaryCleanupBlake3,
                  verifiedTier2CleanupBlake3 == before.tier2CleanupBlake3,
                  verifiedRevision == before.revision, sourceRootObservation == "not_found",
                  ["gate1_passed", "gate3_passed", "cleanup_complete"].contains(verifiedStage),
                  verifiedStage != "cleanup_complete" || verifiedTier2InProgress,
                  [taskKey, requestKey, manifestBlake3, verifiedSnapshotBlake3].allSatisfy(isLowercaseHexDigest)
            else { return false }
            let date = ISO8601DateFormatter()
            date.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
            if date.date(from: observedAt) == nil {
                date.formatOptions = [.withInternetDateTime]
                guard date.date(from: observedAt) != nil else { return false }
            }
            if reference.deliveryIntent.kind == "local" {
                return verifiedStage == "gate1_passed" && !verifiedTier2InProgress
                    && verifiedOutputCount > 0 && verifiedPrimaryPhotosCount == 0 && verifiedOriginalPhotosCount == 0
            }
            return (verifiedStage == "gate3_passed" || (verifiedStage == "cleanup_complete" && verifiedTier2InProgress))
                && verifiedOutputCount == verifiedPrimaryPhotosCount
                && (verifiedPrimaryPhotosCount > 0 || verifiedOriginalPhotosCount > 0)
        }

        var summary: String {
            localized("retry.finalized.checked", String(verifiedOutputCount),
                String(verifiedPrimaryPhotosCount), String(verifiedOriginalPhotosCount))
        }
    }
    static let requestPrefix = "MFB_FAST_IMG_FAILED_RETRY_REQUEST="
    static let confirmedPrefix = "MFB_FAST_IMG_RETRY_REUSED_CONFIRMED="
    static let finalizedPrefix = "MFB_FAST_IMG_RETRY_FINALIZED_CONFIRMED="
    static let historyRequestPrefix = "MFB_HISTORY_FAST_IMG_FAILED_RETRY_REQUEST="
    static let historyReusedPrefix = "MFB_HISTORY_FAST_IMG_RETRY_REUSED="
    static let historyFinalizedPrefix = "MFB_HISTORY_FAST_IMG_RETRY_FINALIZED="
    let schemaVersion: Int
    let runId: String
    let sourceDirectory: String
    let parentWorkingCopy: String
    let parentTaskKey: String
    let requestKey: String
    let childWorkingCopy: String
    let strategy: String
    let deliveryIntent: DeliveryIntent
    let inputPath: String?
    let childSnapshotBefore: ChildSnapshot?
    let newlyProcessed: Int?
    let newlyDelivered: Int?
    let newlySavedBytes: Int?
    let evidence: FinishEvidence?

    func sameRequest(as other: Self) -> Bool {
        runId == other.runId && parentTaskKey == other.parentTaskKey && requestKey == other.requestKey
            && strategy == other.strategy && deliveryIntent == other.deliveryIntent
            && inputPath == other.inputPath && childSnapshotBefore == other.childSnapshotBefore
            && FastImgDeliveryReceipt.samePath(sourceDirectory, other.sourceDirectory)
            && FastImgDeliveryReceipt.samePath(parentWorkingCopy, other.parentWorkingCopy)
            && FastImgDeliveryReceipt.samePath(childWorkingCopy, other.childWorkingCopy)
    }
    func matchesInput(_ input: String?) -> Bool {
        FastImgDeliveryReceipt.samePath(inputPath ?? sourceDirectory, input)
    }
    static func decode(_ line: String, prefix: String, reused: Bool, finalized: Bool = false) throws -> Self? {
        guard line.hasPrefix(prefix) else { return nil }
        let data = Data(line.dropFirst(prefix.count).utf8)
        var fields: Set<String> = ["schema_version", "run_id", "source_directory", "parent_working_copy",
            "parent_task_key", "request_key", "child_working_copy", "strategy", "delivery_intent"]
        if reused || finalized { fields.formUnion(["newly_processed", "newly_delivered", "newly_saved_bytes"]) }
        if finalized { fields.insert("evidence") }
        guard data.count <= 16_384, let object = try JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { throw HostError(message: localized("retry.invalid")) }
        let extended = object.keys.contains("input_path") || object.keys.contains("child_snapshot_before")
        if extended { fields.formUnion(["input_path", "child_snapshot_before"]) }
        guard Set(object.keys) == fields, !finalized || extended,
              let delivery = object["delivery_intent"] as? [String: Any], let kind = delivery["kind"] as? String,
              (kind == "local" && Set(delivery.keys) == ["kind"])
                || (kind == "photos" && Set(delivery.keys) == ["kind", "library_path", "naming_policy"])
        else { throw HostError(message: localized("retry.invalid")) }
        if let snapshot = object["child_snapshot_before"] as? [String: Any] {
            var keys = Set(snapshot.keys)
            for field in ["primary_cleanup_blake3", "tier2_cleanup_blake3"] where keys.remove(field) != nil {
                guard let digest = snapshot[field] as? String, isLowercaseHexDigest(digest)
                else { throw HostError(message: localized("retry.invalid")) }
            }
            guard keys == ["snapshot_blake3", "revision", "manifest_blake3", "task_key"]
            else { throw HostError(message: localized("retry.invalid")) }
        }
        if finalized {
            let evidenceFields: Set<String> = ["schema", "task_key", "request_key", "manifest_blake3",
                "verified_snapshot_blake3", "verified_revision", "verified_stage", "verified_tier2_in_progress",
                "verified_error", "source_root_observation", "verified_output_count", "verified_primary_photos_count",
                "verified_original_photos_count", "observed_at"]
            guard let evidence = object["evidence"] as? [String: Any]
            else { throw HostError(message: localized("retry.invalid")) }
            var keys = Set(evidence.keys)
            for field in ["verified_primary_cleanup_blake3", "verified_tier2_cleanup_blake3"] where keys.remove(field) != nil {
                guard let digest = evidence[field] as? String, isLowercaseHexDigest(digest)
                else { throw HostError(message: localized("retry.invalid")) }
            }
            guard keys == evidenceFields
            else { throw HostError(message: localized("retry.invalid")) }
        }
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        let value = try decoder.decode(Self.self, from: data)
        guard value.schemaVersion == 1, validHistoryIdentity(value.runId),
              isLowercaseHexDigest(value.parentTaskKey), isLowercaseHexDigest(value.requestKey),
              [value.sourceDirectory, value.parentWorkingCopy, value.childWorkingCopy].allSatisfy(FastImgFailedRetryAvailable.path),
              value.parentWorkingCopy != value.childWorkingCopy, ["jxl", "avif", "gif", "hevc-mov", "apple-vid"].contains(value.strategy),
              value.deliveryIntent.libraryPath.map(FastImgFailedRetryAvailable.path) ?? true,
              value.deliveryIntent.kind != "photos" || value.deliveryIntent.namingPolicy?.isEmpty == false,
               !extended || value.inputPath.map(FastImgFailedRetryAvailable.path) == true,
               value.childSnapshotBefore?.valid ?? true,
               !(reused || finalized) || (value.newlyProcessed == 0 && value.newlyDelivered == 0 && value.newlySavedBytes == 0),
               !finalized || value.evidence?.matches(value) == true
        else { throw HostError(message: localized("retry.invalid")) }
        return value
    }
    func detail(privacy: Bool) -> String {
        let reference = localized("retry.reference") + "\n"
            + localized("retry.parent", DisplayPrivacy.path(parentWorkingCopy, hidden: privacy)) + "\n"
            + localized("retry.child", DisplayPrivacy.path(childWorkingCopy, hidden: privacy))
        guard let evidence else { return reference }
        return reference + "\n\n" + evidence.summary + "\n" + localized("retry.finalized.source_absent")
    }
}

struct FastImgFailedRetrySelection {
    let sourceDirectory: String
    let parentWorkingCopy: String
    let strategy: String
    let shortestPath: Bool
    let archive: Bool
}

func validFastImgCleanupPath(_ value: String) -> Bool {
    let bytes = value.utf8
    guard bytes.first == 47, !bytes.contains(0) else { return false }
    // Foundation's URL standardization can rewrite existing macOS path aliases.
    // A saved path must keep the same identity even if it later disappears.
    return bytes.dropFirst().split(separator: 47, omittingEmptySubsequences: false).allSatisfy {
        !$0.isEmpty && !$0.elementsEqual(".".utf8) && !$0.elementsEqual("..".utf8)
    }
}

struct FastImgCleanupRecoverySelection: Equatable {
    let sourceDirectory: String
    let workingCopy: String
    let strategy: String

    static func == (lhs: Self, rhs: Self) -> Bool {
        FastImgDeliveryReceipt.samePath(lhs.sourceDirectory, rhs.sourceDirectory)
            && FastImgDeliveryReceipt.samePath(lhs.workingCopy, rhs.workingCopy)
            && lhs.strategy == rhs.strategy
    }

    var sourceIsAbsent: Bool {
        guard validFastImgCleanupPath(sourceDirectory) else { return false }
        var metadata = stat()
        return Darwin.lstat(sourceDirectory, &metadata) == -1 && errno == ENOENT
    }
}

struct FastImgDeliveryReceipt: Codable, Equatable {
    struct FailedSourceProof: Codable, Equatable {
        let invocationId: String
        let verifiedRelativePaths: [String]
    }
    private struct QuarantineLocations: Codable, Equatable {
        let workingCopies: Int
        let photosOriginals: Int
        let affected: Int
    }

    struct OriginalDelivery: Codable, Equatable {
        let photosVerified: Int
        let sourceCleanupConfirmed: Int

        var summary: String {
            localized("result.original_delivery_counts", String(photosVerified), String(sourceCleanupConfirmed),
                      String(photosVerified - sourceCleanupConfirmed))
        }
    }

    static let prefix = "MFB_FAST_IMG_RESULT="
    static let historyPrefix = "MFB_HISTORY_FAST_IMG_RESULT="
    let schemaVersion: Int
    let succeeded: Int
    let skipped: Int
    let ignored: Int
    let failed: Int
    let unprocessed: Int
    let encoded: Int
    let photosVerified: Int
    let originalDelivery: OriginalDelivery?
    let sourceRetained: Int?
    let failedSourcesRetained: Int?
    let failedSourcesVerified: Int?
    let failuresOutsideRetryInventory: Int?
    let failedSourceVerificationError: String?
    let failedSourceProof: FailedSourceProof?
    let retentionUnknownReason: String?
    let discoveryOutcome: String?
    let primaryCleanupComplete: Bool
    let finalizationError: String?
    let photosDeliveryDeferred: Bool?
    let primaryVerificationComplete: Bool?
    let retainedOnlyComplete: Bool?
    let photosQuarantineBlocked: Int?
    private let photosQuarantineLocations: QuarantineLocations?
    let sourceDirectory: String?
    let outputDirectory: String?

    var counts: [Int?] { [succeeded, skipped, failed, ignored] }
    var hasEmptyDiscovery: Bool { discoveryOutcome == "no_eligible_sources" }

    func confirmsEmptyDiscovery(counts: [Int?], pending: Int?, selection: String?, runID: String?,
                                cleanups: [OutputCleanupReceipt]) -> Bool {
        guard matchesEmptySelection(selection), counts == self.counts, pending == 0, let runID,
              let outputDirectory, Self.absolute(outputDirectory), cleanups.count == 1,
              let cleanup = cleanups.first, cleanup.run_id == runID else { return false }
        return cleanup.outcome == "not_requested" && Self.samePath(cleanup.output_path, outputDirectory)
    }

    func matchesEmptySelection(_ selection: String?) -> Bool {
        guard hasEmptyDiscovery, let selection, Self.absolute(selection),
              let sourceDirectory, Self.absolute(sourceDirectory) else { return false }
        return Self.samePath(selection, sourceDirectory)
            || (ignored == 1 && Self.samePath((selection as NSString).deletingLastPathComponent, sourceDirectory))
    }

    var isDeferred: Bool { photosDeliveryDeferred == true }
    var isRetainedOnly: Bool { retainedOnlyComplete == true }
    var isValid: Bool {
        guard schemaVersion == 1,
              let total = processingCountTotal(counts + [unprocessed]),
              let capacity = processingCountTotal([succeeded, unprocessed]),
              encoded >= 0, encoded <= capacity, photosVerified >= 0, photosVerified <= capacity else { return false }
        if discoveryOutcome != nil {
            guard hasEmptyDiscovery, succeeded == 0, failed == 0, skipped == 0, unprocessed == 0,
                  encoded == 0, photosVerified == 0, sourceRetained == 0,
                  primaryVerificationComplete == false, !primaryCleanupComplete,
                  photosDeliveryDeferred == false, retainedOnlyComplete == false,
                  finalizationError == nil, retentionUnknownReason == nil, photosQuarantineBlocked == nil,
                  originalDelivery == nil, failedSourcesRetained == 0, failedSourcesVerified == 0,
                  failedSourceProof == nil, failedSourceVerificationError == nil else { return false }
        }
        if let original = originalDelivery {
            guard original.photosVerified > 0, original.photosVerified <= photosVerified,
                  (0...original.photosVerified).contains(original.sourceCleanupConfirmed),
                  original.sourceCleanupConfirmed <= succeeded,
                  original.photosVerified - original.sourceCleanupConfirmed <= unprocessed else { return false }
        }
        if let failuresOutsideRetryInventory, !(0...failed).contains(failuresOutsideRetryInventory) { return false }
        if let failedSourcesRetained, !(0...failed).contains(failedSourcesRetained) { return false }
        if let failedSourcesVerified, !(0...failed).contains(failedSourcesVerified) { return false }
        if let proof = failedSourceProof {
            let paths = proof.verifiedRelativePaths
            guard validHistoryIdentity(proof.invocationId), !paths.isEmpty, paths.count <= min(8, failed),
                  failedSourcesVerified.map({ paths.count <= $0 }) != false,
                  Set(paths.map { Data($0.utf8) }).count == paths.count,
                  paths.allSatisfy({ path in
                      path.utf8.count <= 256 && !path.utf8.contains(0)
                          && path.split(separator: "/", omittingEmptySubsequences: false)
                              .allSatisfy { !$0.isEmpty && $0 != "." && $0 != ".." }
                          && !path.isEmpty
                  }) else { return false }
        }
        if let sourceRetained {
            guard sourceRetained >= 0, sourceRetained <= total, retentionUnknownReason == nil,
                  failedSourcesRetained.map({ $0 <= sourceRetained }) != false else { return false }
        } else if retentionUnknownReason?.isEmpty != false { return false }
        if isDeferred {
            guard primaryVerificationComplete == true, unprocessed > 0, !primaryCleanupComplete,
                  finalizationError?.isEmpty == false,
                  let sourceDirectory, let outputDirectory,
                  Self.absolute(sourceDirectory), Self.absolute(outputDirectory) else { return false }
        }
        if isRetainedOnly {
            guard !isDeferred, !primaryCleanupComplete, succeeded == 0, unprocessed == 0,
                  encoded == 0, photosVerified == 0, failed > 0,
                  let retained = processingCountTotal([failed, skipped]), sourceRetained == retained,
                  failedSourcesRetained == failed, failedSourcesVerified == failed,
                  failedSourceVerificationError == nil, finalizationError == nil,
                  let sourceDirectory, let outputDirectory,
                  Self.absolute(sourceDirectory), Self.absolute(outputDirectory) else { return false }
        }
        if let quarantined = photosQuarantineBlocked {
            guard quarantined > 0, quarantined <= unprocessed, !isDeferred, !isRetainedOnly,
                  primaryVerificationComplete == true,
                  !primaryCleanupComplete, succeeded == 0, failed == 0, unprocessed > 0,
                  encoded == unprocessed, photosVerified == unprocessed,
                  let retained = processingCountTotal([skipped, unprocessed]), sourceRetained == retained,
                  failedSourcesRetained == 0, failedSourcesVerified == 0,
                  failedSourceVerificationError == nil, finalizationError?.isEmpty == false,
                  let sourceDirectory, let outputDirectory,
                  Self.absolute(sourceDirectory), Self.absolute(outputDirectory) else { return false }
        }
        if let locations = photosQuarantineLocations {
            guard locations.affected > 0, locations.affected == photosQuarantineBlocked,
                  (0...locations.affected).contains(locations.workingCopies),
                  (0...locations.affected).contains(locations.photosOriginals),
                  locations.photosOriginals >= locations.affected - locations.workingCopies else { return false }
        }
        return true
    }
    // Presentation evidence only; this does not authorize cleanup or retry.
    var hasMixedDeliveryFacts: Bool {
        succeeded > 0 && failed > 0 && unprocessed == 0 && photosVerified == succeeded
            && processingCountTotal([encoded, originalDelivery?.photosVerified ?? 0]) == succeeded
            && failedSourcesRetained == failed && failedSourcesVerified == failed
            && failedSourceVerificationError == nil && primaryVerificationComplete == true
            && primaryCleanupComplete && finalizationError == nil && !isDeferred && !isRetainedOnly
    }
    var workingCopyRetentionText: String? {
        guard let count = failuresOutsideRetryInventory, count > 0, hasMixedDeliveryFacts else { return nil }
        return localized("cleanup.retained_outside_retry_list", String(count))
    }

    var allFailedSourcesEligibleForRetry: Bool {
        (failuresOutsideRetryInventory ?? 0) == 0 && failedSourcesRetained == failed
            && failedSourcesVerified == failed && failedSourceVerificationError == nil
    }
    static func absolute(_ path: String) -> Bool { path.hasPrefix("/") && !path.utf8.contains(0) }
    static func samePath(_ left: String?, _ right: String?) -> Bool {
        guard let left, let right else { return false }
        return Data(left.utf8) == Data(right.utf8)
    }
    func recordsVerifiedSource(_ absolutePath: String, invocationID: String) -> Bool {
        guard let proof = failedSourceProof, proof.invocationId == invocationID,
              let sourceDirectory, Self.absolute(sourceDirectory) else { return false }
        let base = sourceDirectory.hasSuffix("/") ? sourceDirectory : sourceDirectory + "/"
        return proof.verifiedRelativePaths.contains { Self.samePath(base + $0, absolutePath) }
    }
    static func decode(_ line: String, prefix: String = FastImgDeliveryReceipt.prefix) throws -> Self? {
        guard line.hasPrefix(prefix) else { return nil }
        let data = Data(line.dropFirst(prefix.count).utf8)
        guard data.count <= 32_768,
              let fields = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              ["source_retained", "failed_sources_retained", "failed_sources_verified", "failed_source_verification_error",
               "retention_unknown_reason", "finalization_error"].allSatisfy({ fields[$0] != nil }) else {
            throw HostError(message: localized("result.delivery_invalid"))
        }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let receipt = try decoder.decode(Self.self, from: data)
        guard receipt.isValid else { throw HostError(message: localized("result.delivery_invalid")) }
        return receipt
    }
    var deferredDetails: String {
        localized("result.delivery_deferred_facts", String(encoded), String(photosVerified)) + "\n"
            + localized("result.delivery_recorded_output", outputDirectory ?? localized("result.unknown")) + "\n"
            + localized("result.delivery_recorded_note")
    }

    var finalPhotosQuarantineCount: Int? {
        if let photosQuarantineBlocked { return photosQuarantineBlocked }
        let prefix = "Gate 2 failed: "
        let check = "quarantine expected=0 quarantined actual="
        guard !isDeferred, !primaryCleanupComplete,
              let error = finalizationError, error.hasPrefix(prefix),
              let suffix = error.range(of: "; wc preserved at ") else { return nil }
        let checks = error[..<suffix.lowerBound].dropFirst(prefix.count).components(separatedBy: "; ")
        guard let result = checks.first(where: { $0.hasPrefix(check) }) else { return nil }
        let value = result.dropFirst(check.count)
        guard value.utf8.allSatisfy({ (48...57).contains($0) }), let count = Int(value), count > 0 else { return nil }
        return count
    }

    var finalPhotosQuarantineLocationsText: String? {
        guard let locations = photosQuarantineLocations else { return nil }
        return localized("result.final_photos_quarantine_locations", String(locations.affected),
                         String(locations.workingCopies), String(locations.photosOriginals))
    }

    func hasBlockedOutputCleanup(_ receipts: [OutputCleanupReceipt]) -> Bool {
        receipts.contains { $0.outcome == "verification_blocked" && Self.samePath($0.output_path, outputDirectory) }
    }
}

struct OutputCleanupReceipt: Decodable, Equatable {
    struct ResidualInventory: Decodable, Equatable {
        struct Entry: Decodable, Equatable {
            let relative_path: String
            let kind: String

            var valid: Bool {
                let parts = relative_path.split(separator: "/", omittingEmptySubsequences: false)
                return !relative_path.isEmpty && relative_path.utf8.count <= 512
                    && !relative_path.utf8.contains(0)
                    && parts.allSatisfy { !$0.isEmpty && $0 != "." && $0 != ".." }
                    && ["regular_file", "directory", "symlink", "other"].contains(kind)
            }
        }

        let state: String
        let regular_files: Int?
        let regular_bytes: UInt64?
        let directories: Int?
        let symlinks: Int?
        let other_entries: Int?
        let error: String?
        let sample: [Entry]
        let sample_truncated: Bool

        static func hasKnownFields(_ object: Any) -> Bool {
            guard let fields = object as? [String: Any],
                  Set(fields.keys) == ["state", "regular_files", "regular_bytes", "directories",
                    "symlinks", "other_entries", "error", "sample", "sample_truncated"],
                  let entries = fields["sample"] as? [[String: Any]] else { return false }
            return entries.allSatisfy { Set($0.keys) == ["relative_path", "kind"] }
        }

        var valid: Bool {
            let counts = [regular_files, directories, symlinks, other_entries]
            switch state {
            case "unknown":
                return counts.allSatisfy { $0 == nil } && regular_bytes == nil
                    && sample.isEmpty && !sample_truncated
                    && error.map { ["entry_limit", "depth_limit", "inspection_failed", "directory_changed", "count_overflow"].contains($0) } == true
            case "observed":
                guard error == nil, regular_bytes != nil, counts.allSatisfy({ ($0 ?? -1) >= 0 }),
                      let total = processingCountTotal(counts), total <= 16_384,
                      sample.count <= 12, sample.allSatisfy(\.valid),
                      Set(sample.map { Data($0.relative_path.utf8) }).count == sample.count,
                      sample_truncated == (sample.count < total),
                      regular_files != 0 || regular_bytes == 0 else { return false }
                return zip(["regular_file", "directory", "symlink", "other"], counts).allSatisfy { kind, count in
                    sample.filter { $0.kind == kind }.count <= (count ?? 0)
                }
            default: return false
            }
        }

        func detail(privacy: Bool) -> [String] {
            guard state == "observed", let files = regular_files, let bytes = regular_bytes,
                  let directories, let symlinks, let other = other_entries else {
                return [localized("cleanup.residual.unknown")]
            }
            var lines = [localized("cleanup.residual.counts", String(files), String(bytes),
                String(directories), String(symlinks), String(other))]
            if !privacy {
                lines += sample.map { localized("cleanup.residual.entry", localized("cleanup.residual.kind.\($0.kind)"),
                    String(reflecting: $0.relative_path)) }
                if sample_truncated { lines.append(localized("cleanup.residual.sample_truncated")) }
            }
            return lines
        }
    }

    static let prefix = "MFB_OUTPUT_CLEANUP="
    static let historyPrefix = "MFB_HISTORY_OUTPUT_CLEANUP="
    let schema_version: Int
    let run_id: String?
    let output_path: String
    let outcome: String
    let removed_files: Int?
    let already_absent_files: Int?
    let pruned_directories: Int?
    let error: String?
    var residual_inventory: ResidualInventory? = nil

    static func decode(_ line: String, prefix: String = OutputCleanupReceipt.prefix) throws -> Self? {
        guard line.hasPrefix(prefix) else { return nil }
        let data = Data(line.dropFirst(prefix.count).utf8)
        let fields: Set<String> = ["schema_version", "run_id", "output_path", "outcome",
            "removed_files", "already_absent_files", "pruned_directories", "error", "residual_inventory"]
        guard line.utf8.count < 64 * 1_024,
              let object = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              Set(object.keys).isSubset(of: fields),
              ["schema_version", "output_path", "outcome", "error"].allSatisfy({ object[$0] != nil }),
              object["residual_inventory"].map(ResidualInventory.hasKnownFields) ?? true
        else { throw HostError(message: localized("cleanup.invalid")) }
        let receipt = try JSONDecoder().decode(Self.self, from: data)
        guard receipt.valid else { throw HostError(message: localized("cleanup.invalid")) }
        return receipt
    }

    var valid: Bool {
        guard schema_version == 1, output_path.hasPrefix("/"), !output_path.utf8.contains(0),
              run_id.map(validHistoryIdentity) ?? true,
              residual_inventory.map({ outcome == "residual" && $0.valid }) ?? true else { return false }
        let counts = [removed_files, already_absent_files, pruned_directories]
        let measured = counts.compactMap { $0 }
        guard measured.allSatisfy({ $0 >= 0 }),
              measured.isEmpty || processingCountTotal(measured.map(Optional.some)) != nil else { return false }
        switch outcome {
        case "removed", "residual": return counts.allSatisfy({ $0 != nil }) && error == nil
        case "already_absent", "not_requested", "verification_blocked":
            return counts.allSatisfy({ $0 == nil }) && error == nil
        case "failed": return error?.isEmpty == false
        default: return false
        }
    }

    var needsAttention: Bool { ["residual", "failed", "verification_blocked"].contains(outcome) }
    var statusText: String { localized("cleanup.outcome.\(outcome)") }
    var detailText: String { detailText(privacy: false) }

    static func privateLogDetail(_ line: String) -> String? {
        let raw = LogTone.message(line)
        guard raw.hasPrefix(prefix) else { return nil }
        return (try? decode(raw))?.detailText(privacy: true) ?? localized("cleanup.invalid")
    }

    func detailText(privacy: Bool) -> String {
        let unknown = localized("cleanup.not_measured")
        var lines = [statusText, output_path]
        let hasCleanupCounts = !["not_requested", "verification_blocked", "already_absent"].contains(outcome)
        if hasCleanupCounts {
            lines.append(localized("cleanup.counts", removed_files.map(String.init) ?? unknown,
                already_absent_files.map(String.init) ?? unknown, pruned_directories.map(String.init) ?? unknown))
        }
        if let error { lines.append(error) }
        if outcome == "residual" {
            lines += residual_inventory?.detail(privacy: privacy) ?? [localized("cleanup.residual.not_recorded")]
        }
        if hasCleanupCounts {
            lines.append(localized("cleanup.scope"))
        }
        return lines.joined(separator: "\n")
    }

    var recordedObject: [String: Any] {
        var object: [String: Any] = ["schema_version": schema_version, "run_id": run_id as Any? ?? NSNull(),
         "output_path": output_path, "outcome": outcome, "removed_files": removed_files as Any? ?? NSNull(),
         "already_absent_files": already_absent_files as Any? ?? NSNull(),
         "pruned_directories": pruned_directories as Any? ?? NSNull(), "error": error as Any? ?? NSNull()]
        if let inventory = residual_inventory {
            object["residual_inventory"] = ["state": inventory.state,
                "regular_files": inventory.regular_files as Any? ?? NSNull(),
                "regular_bytes": inventory.regular_bytes as Any? ?? NSNull(),
                "directories": inventory.directories as Any? ?? NSNull(),
                "symlinks": inventory.symlinks as Any? ?? NSNull(),
                "other_entries": inventory.other_entries as Any? ?? NSNull(),
                "error": inventory.error as Any? ?? NSNull(),
                "sample": inventory.sample.map { ["relative_path": $0.relative_path, "kind": $0.kind] },
                "sample_truncated": inventory.sample_truncated]
        }
        return object
    }
}

private struct CurrentCleanupInventory: Decodable {
    enum State: String, Decodable { case observed, absent, unknown }
    enum Category: String, Decodable, CaseIterable {
        case regenerableOwned = "regenerable_owned"
        case recoveryProtected = "recovery_protected"
        case unknown
    }
    enum Reason: String, Decodable {
        case unsafePath = "unsafe_path"
        case inspectionFailed = "inspection_failed"
        case entryLimit = "entry_limit"
        case depthLimit = "depth_limit"
        case countOverflow = "count_overflow"
        case directoryChanged = "directory_changed"
        case checkpointUnavailable = "checkpoint_unavailable"
        case unsupportedPlatform = "unsupported_platform"
    }
    struct Group: Decodable {
        let category: Category
        let files: Int
        let bytes: UInt64
        let sample: [String]
        let sample_truncated: Bool
    }

    let schema_version: Int
    let kind: String
    let output_path: String
    let state: State
    let reason: Reason?
    let categories: [Group]
    let directories: Int?
    let symlinks: Int?
    let other_entries: Int?
    struct AdjacentCandidates: Decodable {
        let state: State
        let reason: Reason?
        let roots, regular_files: UInt?
        let logical_bytes: UInt64?

        var valid: Bool {
            switch state {
            case .unknown: return reason != nil && roots == nil && regular_files == nil && logical_bytes == nil
            case .absent: return false
            case .observed:
                guard reason == nil, let roots, let regular_files, let logical_bytes,
                      roots <= 4096, regular_files <= 4096 - roots else { return false }
                return (roots > 0 || regular_files == 0) && (regular_files > 0 || logical_bytes == 0)
            }
        }

        var detail: String? {
            if let roots, roots > 0, let regular_files, let logical_bytes {
                return localized("cleanup.inventory.adjacent", String(roots), String(regular_files), String(logical_bytes))
            }
            return reason.map { localized("cleanup.inventory.adjacent_unmeasured", localized("cleanup.inventory.reason.\($0.rawValue)")) }
        }
    }
    let adjacent_candidates: AdjacentCandidates?

    static func decode(_ data: Data, output: String) throws -> Self {
        guard data.count <= 64 * 1024 else { throw invalidReport() }
        let result = try JSONDecoder().decode(Self.self, from: data)
        guard result.schema_version == 1, result.kind == "fast_img_cleanup_inventory",
              FastImgDeliveryReceipt.absolute(result.output_path),
              FastImgDeliveryReceipt.samePath(result.output_path, output), result.valid else { throw invalidReport() }
        return result
    }

    private static func invalidReport() -> HostError {
        HostError(message: localized("cleanup.inventory.unavailable"))
    }

    private var valid: Bool {
        if let adjacent_candidates, state == .unknown || !adjacent_candidates.valid { return false }
        if state == .unknown {
            return reason != nil && categories.isEmpty && directories == nil && symlinks == nil && other_entries == nil
        }
        let countLimit = 16_384
        guard reason == nil, categories.map(\.category) == Category.allCases,
              let directories, let symlinks, let other_entries,
              [directories, symlinks, other_entries].allSatisfy({ (0...countLimit).contains($0) }),
              categories.allSatisfy({ group in
                  (0...countLimit).contains(group.files) && (group.files > 0 || group.bytes == 0)
                      && group.sample.count <= min(12, group.files)
                      && group.sample_truncated == (group.sample.count < group.files)
                      && group.sample.allSatisfy(Self.relativeSample)
              }) else { return false }
        let count = categories.reduce(directories + symlinks + other_entries) { $0 + $1.files }
        let paths = categories.flatMap(\.sample).map { Data($0.utf8) }
        return count <= countLimit && Set(paths).count == paths.count && (state != .absent || count == 0)
    }

    private static func relativeSample(_ path: String) -> Bool {
        !path.isEmpty && path.utf8.count <= 512 && !path.utf8.contains(0)
            && path.split(separator: "/", omittingEmptySubsequences: false)
                .allSatisfy { !$0.isEmpty && $0 != "." && $0 != ".." }
    }

    func detail(privacy: Bool) -> String {
        switch state {
        case .absent:
            return [localized("cleanup.inventory.absent"), adjacent_candidates?.detail].compactMap { $0 }.joined(separator: "\n\n")
        case .unknown: return reason.map { localized("cleanup.inventory.reason.\($0.rawValue)") }
            ?? localized("cleanup.inventory.unavailable")
        case .observed: break
        }
        guard let directories, let symlinks, let other_entries else {
            return localized("cleanup.inventory.unavailable")
        }
        var lines = categories.map { group in
            let label = localized("cleanup.inventory.category.\(group.category.rawValue)")
            return ([localized("cleanup.inventory.group", label, String(group.files), String(group.bytes))]
                + (privacy ? [] : group.sample.map { "  " + String(reflecting: $0) })
                + (!privacy && group.sample_truncated ? [localized("cleanup.residual.sample_truncated")] : []))
                .joined(separator: "\n")
        }
        lines.append(localized("cleanup.inventory.other", String(directories), String(symlinks), String(other_entries)))
        if let adjacent = adjacent_candidates?.detail { lines.append(adjacent) }
        return lines.joined(separator: "\n\n")
    }
}

private func queryCurrentCleanupInventory(_ output: String) throws -> CurrentCleanupInventory {
    guard let binary = ProcessorLocator.resolveTool(named: "verify") else {
        throw HostError(message: localized("cleanup.inventory.unavailable"))
    }
    let data = try settingsToolOutput(binary, arguments: ["--fast-img-cleanup-inventory", output])
    return try CurrentCleanupInventory.decode(data, output: output)
}

fileprivate struct HistoricalOutputCleanup: Codable, Equatable {
    static let prefix = "MFB_HISTORY_HISTORICAL_OUTPUT_CLEANUP="

    struct Entry: Codable, Equatable {
        let output_path: String
        let outcome: String
        let regular_files: Int?
        let regular_bytes: UInt64?

        var needsAttention: Bool { ["retained_recovery", "retained_nonempty", "blocked"].contains(outcome) }
        var valid: Bool {
            let retained = ["retained_recovery", "retained_local_delivery", "retained_nonempty", "retained_empty"].contains(outcome)
            guard output_path.hasPrefix("/"), !output_path.utf8.contains(0), output_path.utf8.count <= 1024,
                  retained || ["removed", "absent", "blocked"].contains(outcome) else { return false }
            if outcome == "retained_empty" { return regular_files == 0 && regular_bytes == 0 }
            guard let files = regular_files, let bytes = regular_bytes else { return regular_files == nil && regular_bytes == nil }
            return retained && (0...16_384).contains(files) && (files != 0 || bytes == 0)
        }
    }

    let schema_version: Int
    let run_id: String
    let current_output: String
    let entries: [Entry]
    let omitted: Int
    let enumeration_failed: Bool
    let source_absent: Bool

    var valid: Bool {
        schema_version == 1 && validHistoryIdentity(run_id) && current_output.hasPrefix("/")
            && !current_output.utf8.contains(0) && entries.count <= 8 && omitted >= 0
            && !(enumeration_failed && source_absent)
            && (!(enumeration_failed || source_absent) || entries.isEmpty && omitted == 0)
            && Set(entries.map { Data($0.output_path.utf8) }).count == entries.count
            && entries.allSatisfy { $0.valid && !FastImgDeliveryReceipt.samePath($0.output_path, current_output) }
    }

    var needsAttention: Bool { enumeration_failed || omitted > 0 || entries.contains(where: \.needsAttention) }

    func detail(privacy: Bool) -> String {
        var lines = [localized("cleanup.historical.title")]
        if enumeration_failed { lines.append(localized("cleanup.historical.enumeration_failed")) }
        if source_absent { lines.append(localized("cleanup.historical.source_absent")) }
        if omitted > 0 { lines.append(localized("cleanup.historical.omitted", omitted)) }
        if entries.isEmpty && !enumeration_failed && !source_absent && omitted == 0 { lines.append(localized("cleanup.historical.empty")) }
        for entry in entries {
            lines.append(localized("cleanup.historical.\(entry.outcome)"))
            if !privacy { lines.append(String(reflecting: entry.output_path)) }
            if let files = entry.regular_files, let bytes = entry.regular_bytes {
                lines.append(localized("cleanup.historical.counts", String(files), String(bytes)))
            } else if entry.outcome.hasPrefix("retained_") || entry.outcome == "blocked" {
                lines.append(localized("cleanup.residual.unknown"))
            }
        }
        return lines.joined(separator: "\n")
    }
}

private struct HistoryVerification: Decodable, Equatable {
    let schema_version: Int
    let has_warnings: Bool
    let issue_count: Int
    let source_count: Int
    let optimized_count: Int
    let skipped_count: Int
    let failed_count: Int
    let source_remaining_count: Int
    let verified_deleted_count: Int
    let count_status: String?
    let source_path: String?
    let output_path: String?
    var failed_sources_verified: Int? = nil
    var primary_cleanup_complete: Bool? = nil

    var countStatusForDisplay: String? {
        switch count_status {
        case "MISMATCH (0 fewer in optimized)", "MISMATCH (equal file counts, verification requirements unmet)":
            return localized("history.verification.equal_counts_mismatch")
        default: return count_status
        }
    }

    var valid: Bool {
        schema_version == 1 && [issue_count, source_count, optimized_count, skipped_count, failed_count,
                               source_remaining_count, verified_deleted_count].allSatisfy { $0 >= 0 }
            && (failed_sources_verified.map { $0 >= 0 && $0 <= failed_count } ?? true)
    }
}

private struct HistoryInputPlan: Decodable, Equatable {
    struct Input: Decodable, Equatable {
        let source: String
        let output: String?
        let in_place: Bool
        let requires_verification: Bool
    }
    let schema_version: Int
    let inputs: [Input]

    func valid(for context: HistoryContext) -> Bool {
        func absolute(_ path: String) -> Bool { path.hasPrefix("/") && !path.contains("\0") }
        return schema_version == 1 && context.inputs.count > 1
            && inputs.map(\.source) == context.inputs
            && Set(context.inputs).count == context.inputs.count
            && Set(inputs.compactMap(\.output)).count == inputs.compactMap(\.output).count
            && inputs.allSatisfy {
                absolute($0.source) && ($0.output.map(absolute) ?? true)
                    && $0.in_place == context.in_place
                    && (!$0.in_place || $0.output == nil)
                    && ($0.in_place || $0.output != nil)
                    && (!$0.requires_verification || (!$0.in_place && $0.output != nil))
            }
    }
}

private struct HistoryConfigSnapshot: Hashable {
    let pipeline: String
    let packageVersion: String
    let values: String
    let sources: String

    func comparisonFields() throws -> (values: [String: String], sources: [String: String]) {
        guard let object = try JSONSerialization.jsonObject(with: Data(values.utf8)) as? [String: Any],
              let origins = try JSONSerialization.jsonObject(with: Data(sources.utf8)) as? [String: String]
        else { throw HostError(message: localized("history.config.invalid")) }
        var fields: [String: String] = [:]
        func flatten(_ object: [String: Any], prefix: String = "") throws {
            for (key, value) in object {
                let path = prefix.isEmpty ? key : prefix + "." + key
                if let nested = value as? [String: Any], !nested.isEmpty {
                    try flatten(nested, prefix: path)
                } else {
                    guard fields[path] == nil else { throw HostError(message: localized("history.config.invalid")) }
                    let data = try JSONSerialization.data(withJSONObject: value, options: [.fragmentsAllowed, .sortedKeys])
                    fields[path] = String(decoding: data, as: UTF8.self)
                }
            }
        }
        try flatten(object)
        let sourceFields = try origins.mapValues { value in
            String(decoding: try JSONSerialization.data(withJSONObject: value, options: .fragmentsAllowed), as: UTF8.self)
        }
        return (fields, sourceFields)
    }
}

private struct HistoryConfigMetadata: Decodable {
    let schema_version: Int
    let pipeline: String
    let package_version: String
    let sources: [String: String]
    let invocation_id: String?
}

private enum HistoryFileQueueScope: Int {
    case images = 1
    case media = 2
    case mediaWithXMP = 3
    case mediaWithAAE = 4

    var workerScope: String { self == .images ? "planned_img_workers" : "planned_standard_media_workers" }
    var tailScope: String { self == .images ? "undispatched_standard_img_tail" : "undispatched_standard_media_tail" }
    func covers(_ pipeline: String) -> Bool { pipeline == "img" || (self != .images && pipeline == "vid") }
}

private struct HistoryFilePlan: Decodable {
    static let prefix = "MFB_HISTORY_FILE_PLAN="
    struct Observation: Decodable {
        struct Identity: Decodable, Equatable {
            struct Time: Decodable, Equatable { let secs_since_epoch: UInt64; let nanos_since_epoch: UInt32 }
            let size: UInt64
            let modified_time: Time
            let device: UInt64?
            let inode: UInt64?
            let changed_time: [Int64]?
        }
        let schema_version: Int
        let source: String
        let resolved: String
        let identity: Identity
        let content_blake3: String

        var valid: Bool {
            guard schema_version == 1, isLowercaseHexDigest(content_blake3),
                  [source, resolved].allSatisfy({ $0.hasPrefix("/") && !$0.utf8.contains(0) }),
                  identity.modified_time.nanos_since_epoch < 1_000_000_000 else { return false }
            if let changed = identity.changed_time {
                return changed.count == 2 && (0..<1_000_000_000).contains(changed[1])
                    && identity.device != nil && identity.inode != nil
            }
            return identity.device == nil && identity.inode == nil
        }

        func matches(_ other: Self) -> Bool {
            schema_version == other.schema_version && identity == other.identity && content_blake3 == other.content_blake3
                && source.utf8.elementsEqual(other.source.utf8) && resolved.utf8.elementsEqual(other.resolved.utf8)
        }
    }
    struct Target: Decodable {
        let output_directory: String?
        let base_directory: String?
        let in_place: Bool
    }
    let schema_version: Int
    let run_id: String
    let invocation_id: String
    let action: String
    let pipeline: String
    let source: Observation
    let input_argument: String
    let working_directory: String?
    let target: Target
    let arguments_sha256: String
    let queue_index: Int?
    let queue_total: Int?
    let planned_xmp: String?
    let planned_aae: String?
    let img_fidelity: ImgFidelityPlanEvidence?

    // Only the explicit local diagnostic export exposes paths. These are historical observations.
    func xmpObservation() throws -> Any {
        try sidecarObservation(planned_xmp, extension: "xmp")
    }

    func aaeObservation() throws -> Any {
        try sidecarObservation(planned_aae, extension: "aae")
    }

    private func sidecarObservation(_ witness: String?, extension ext: String) throws -> Any {
        guard let witness, witness.utf8.count <= 64 * 1024 else { throw HistoryParseError.invalid }
        let data = Data(witness.utf8)
        let object = try JSONSerialization.jsonObject(with: data, options: [.fragmentsAllowed])
        if let state = object as? String, ["absent", "ambiguous"].contains(state) { return state }
        guard let wrapper = object as? [String: Any], wrapper.count == 1, let present = wrapper["present"] as? [String: Any],
              Set(present.keys) == ["schema_version", "source", "resolved", "identity", "content_blake3"],
              let identity = present["identity"] as? [String: Any], !identity.values.contains(where: { $0 is NSNull }),
              Set(identity.keys) == ["size", "modified_time"] || Set(identity.keys) == ["size", "modified_time", "device", "inode", "changed_time"],
              let time = identity["modified_time"] as? [String: Any], Set(time.keys) == ["secs_since_epoch", "nanos_since_epoch"],
              let observation = try? JSONDecoder().decode(Observation.self, from: JSONSerialization.data(withJSONObject: present)),
              observation.valid, let media = components(source.source), let sidecar = components(observation.source),
              media.dropLast() == sidecar.dropLast(), let mediaName = media.last, let sidecarName = sidecar.last,
              mediaName != sidecarName else { throw HistoryParseError.invalid }
        let name = String(decoding: mediaName, as: UTF8.self)
        let xmpName = String(decoding: sidecarName, as: UTF8.self)
        let candidate = xmpFilenameKey(xmpName, removingExtension: true)
        guard xmpName.lowercased().hasSuffix("." + ext), candidate != xmpFilenameKey(xmpName, removingExtension: false),
              candidate == xmpFilenameKey(name, removingExtension: true)
                || (ext == "xmp" && candidate == xmpFilenameKey(name, removingExtension: false)) else { throw HistoryParseError.invalid }
        return object
    }

    private func absolute(_ value: String) -> String? {
        guard !value.isEmpty && !value.utf8.contains(0) else { return nil }
        if value.hasPrefix("/") { return value }
        guard let cwd = working_directory, cwd.hasPrefix("/"), !cwd.utf8.contains(0) else { return nil }
        return (cwd == "/" ? "/" : cwd + "/") + value
    }

    static func argumentsFingerprint(_ arguments: [String]) -> String {
        var digest = SHA256()
        for argument in arguments {
            var bytes = Data(argument.utf8)
            bytes.append(0)
            digest.update(data: bytes)
        }
        return digest.finalize().map { String(format: "%02x", $0) }.joined()
    }

    // Compare path components as recorded. Consulting today's filesystem would change
    // the meaning of an old plan if a directory has since moved or become a symlink.
    private func components(_ path: String) -> [Data]? {
        absolute(path)?.utf8.split(separator: 47).filter { !$0.elementsEqual(".".utf8) }.map { Data($0) }
    }

    func matches(_ context: HistoryContext, inputPlan: HistoryInputPlan?) -> Bool {
        guard let scope = HistoryFileQueueScope(rawValue: schema_version), scope.covers(pipeline),
              scope == .images || (queue_index != nil && queue_total != nil),
              action == (pipeline == "img" ? "submit_img" : "submit_vid"),
              context.mode == "auto" || context.mode == (pipeline == "img" ? "images" : "videos"),
              run_id == context.run_id, validHistoryIdentity(invocation_id),
              !context.dry_run, target.in_place == context.in_place, source.valid, isLowercaseHexDigest(arguments_sha256),
              (scope.rawValue >= 3 ? (try? xmpObservation()) != nil : planned_xmp == nil),
              (scope == .mediaWithAAE ? (try? aaeObservation()) != nil : planned_aae == nil),
              img_fidelity.map({ scope.rawValue >= 3 && pipeline == "img" && $0.valid }) ?? true,
              absolute(input_argument)?.utf8.elementsEqual(source.source.utf8) == true,
              [target.output_directory, target.base_directory].compactMap({ $0 }).allSatisfy({ absolute($0) != nil })
        else { return false }
        let scopes: [(String, String?)]
        if context.inputs.count == 1 { scopes = [(context.inputs[0], context.output)] }
        else if let inputPlan { scopes = inputPlan.inputs.map { ($0.source, $0.output) } }
        else { return false }
        guard let sourcePath = components(source.source) else { return false }
        let matches = scopes.filter { input, _ in
            guard let root = components(input), sourcePath.starts(with: root) else { return false }
            let suffix = sourcePath.dropFirst(root.count)
            return !suffix.contains(Data("..".utf8))
                && (suffix.isEmpty || target.base_directory.flatMap(components) == root)
        }
        guard matches.count == 1 else { return false }
        switch (matches[0].1, target.output_directory) {
        case (nil, nil): return true
        case let (expected?, requested?):
            guard let output = components(expected) else { return false }
            return components(requested) == output
        default: return false
        }
    }

    func matches(_ launch: HistoryInvocation) -> Bool {
        let args = launch.arguments
        guard launch.invocation_id == invocation_id, launch.run_id == run_id, launch.pipeline == pipeline,
              launch.plan_arguments_sha256 == arguments_sha256, Self.argumentsFingerprint(args) == arguments_sha256,
              args.first == "run", args.count > 1,
              args[1].utf8.elementsEqual(input_argument.utf8), let index = args.firstIndex(of: "--planned-source"),
              index + 1 < args.count, !args[(index + 1)...].contains("--planned-source"),
              let launched = try? JSONDecoder().decode(Observation.self, from: Data(args[index + 1].utf8)),
              source.matches(launched) else { return false }
        for (flag, witness) in [("--planned-xmp", planned_xmp), ("--planned-aae", planned_aae)] {
            let flags = args.indices.filter { args[$0] == flag }
            if let witness {
                guard flags.count == 1, let index = flags.first, index + 1 < args.count,
                      args[index + 1].utf8.elementsEqual(witness.utf8) else { return false }
            } else if !flags.isEmpty { return false }
        }
        // The launcher writes both optional path arguments immediately after the input.
        var position = 2
        for (flag, value) in [("--output", target.output_directory), ("--base-dir", target.base_directory)] {
            if let value {
                guard position + 1 < args.count, args[position] == flag, args[position + 1].utf8.elementsEqual(value.utf8) else { return false }
                position += 2
            } else if position < args.count, args[position] == flag { return false }
        }
        // Only shared switches before the first worker-specific option can request in-place output.
        let common = ["--recursive", "--force", "--archive", "--plain", "--resume", "--no-resume", "--ultimate", "--in-place", "--verbose"]
        return args[position...].prefix(while: common.contains).contains("--in-place") == target.in_place
    }
}

private struct HistoryFileQueueStop: Decodable {
    static let prefix = "MFB_HISTORY_FILE_QUEUE_STOP="
    let schema_version: Int
    let run_id: String
    let scope: String
    let first_index: Int
    let queue_total: Int
    let tail_sha256: String

    func matches(_ entry: HistoryEntry) -> Bool {
        guard let planScope = entry.fileQueueScope, schema_version == planScope.rawValue, scope == planScope.tailScope,
              run_id == entry.context?.run_id,
              entry.finished == nil, entry.fileQueueStop == nil, !entry.contradictoryFields.contains("file_queue_stop"),
              !entry.contradictoryFields.contains("file_plan"), !entry.invocationEvidenceInvalid,
              !entry.workerExecutionEvidenceInvalid, entry.expectedFilePlanCount == queue_total,
              queue_total == entry.filePlans.count, (0..<queue_total).contains(first_index) else { return false }
        let requested = Set(entry.invocations.map(\.invocation_id))
        let tail = entry.filePlans.values.filter { ($0.queue_index ?? -1) >= first_index }
            .sorted { ($0.queue_index ?? -1) < ($1.queue_index ?? -1) }
        guard tail.count == queue_total - first_index,
              tail.allSatisfy({ !requested.contains($0.invocation_id) && entry.workerExecutions[$0.invocation_id] == nil })
        else { return false }
        return HistoryFilePlan.argumentsFingerprint(tail.flatMap { [$0.invocation_id, $0.arguments_sha256] + [$0.planned_xmp, $0.planned_aae].compactMap { $0 } }) == tail_sha256
    }
}

private struct HistoryFileAdmission: Decodable {
    static let prefix = "MFB_HISTORY_FILE_ADMISSION="
    let schema_version: Int
    let run_id: String
    let invocation_id: String
    let pipeline: String
    let state: String
    let reason_code: String
}

private enum HistoryFileQueueCounts: Equatable {
    case confirmed(total: Int, started: Int, notStarted: Int, unknown: Int)
    case partial(observed: Int, started: Int)
    case invalid

    func text(scope: HistoryFileQueueScope?) -> String {
        let prefix = scope == .images ? "history.worker.queue" : "history.worker.media_queue"
        switch self {
        case let .confirmed(total, started, notStarted, unknown):
            return localized(prefix, String(total), String(started), String(notStarted), String(unknown))
        case let .partial(observed, started):
            return localized(prefix + "_partial", String(observed), String(started))
        case .invalid: return localized(prefix + "_invalid")
        }
    }

    func recordedObject(scope: HistoryFileQueueScope?) -> [String: Any] {
        let workerScope = scope?.workerScope ?? "unknown"
        switch self {
        case let .confirmed(total, started, notStarted, unknown):
            return ["scope": workerScope, "coverage": "complete", "planned": total, "confirmed_started": started,
                    "confirmed_not_started": notStarted, "start_unknown": unknown]
        case let .partial(observed, started):
            return ["scope": workerScope, "coverage": "partial", "observed_plans": observed, "confirmed_started": started]
        case .invalid: return ["scope": workerScope, "coverage": "inconsistent"]
        }
    }
}

private struct HistoryInvocation: Codable {
    struct Binary: Codable {
        let scope: String
        let bytes: UInt64?
        let blake3: String?
        let diagnostic: String?

        var valid: Bool {
            guard scope == "observed_before_launch" else { return false }
            if let bytes, let blake3 {
                return bytes <= UInt64(Int64.max) && diagnostic == nil && blake3.utf8.count == 64
                    && blake3.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
            }
            return bytes == nil && blake3 == nil && diagnostic.map { !$0.isEmpty && $0.utf8.count <= 4096 } == true
        }
    }
    let schema_version: Int
    let invocation_id: String
    let run_id: String?
    let pipeline: String
    let state: String
    let program_requested: String
    let program_path: String?
    let arguments: [String]
    let binary: Binary
    var plan_arguments_sha256: String? = nil

    var valid: Bool {
        guard schema_version == 1, !invocation_id.isEmpty, invocation_id.utf8.count <= 256,
              run_id.map(validHistoryIdentity) ?? true,
              invocation_id.rangeOfCharacter(from: .controlCharacters) == nil,
              ["img", "vid", "cmd"].contains(pipeline), state == "launch_requested",
              !program_requested.isEmpty, program_requested.utf8.count <= 32 * 1024, !program_requested.contains("\0"),
              program_path.map({ $0.hasPrefix("/") && !$0.contains("\0") }) ?? true,
              arguments.count <= 4096, binary.valid, program_path != nil || binary.blake3 == nil else { return false }
        var bytes = 0
        for argument in arguments {
            guard !argument.contains("\0"), argument.utf8.count <= 256 * 1024 - bytes else { return false }
            bytes += argument.utf8.count
        }
        return true
    }
}

struct HistoryWorkerExecution: Codable, Equatable {
    let schema_version: Int
    let scope: String
    let invocation_id: String
    let run_id: String?
    let pipeline: String
    let state: String
    let pid: UInt32
    let exit_code: Int32?
    let signal: Int32?

    var valid: Bool {
        guard schema_version == 1, scope == "os_child_process", pid > 0,
              validHistoryIdentity(invocation_id), run_id.map(validHistoryIdentity) ?? true,
              ["img", "vid", "cmd"].contains(pipeline) else { return false }
        if state == "spawned" { return exit_code == nil && signal == nil }
        return state == "exited" && ((exit_code != nil && signal == nil)
            || (exit_code == nil && signal.map { $0 > 0 } == true))
    }
}

private struct HistoryOutputStorage: Codable, Equatable {
    static let prefix = "MFB_HISTORY_OUTPUT_STORAGE="
    let schema_version: Int
    let scope: String
    let run_id: String?
    let invocation_id: String
    let pipeline: String
    let state: String
    let observed_records: UInt64?
    let committed_records: UInt64
    let committed_utf8_bytes: UInt64
    let capture_complete: Bool
    let diagnostic: String?

    var valid: Bool {
        guard schema_version == 1, scope == "captured_worker_output",
              validHistoryIdentity(invocation_id), run_id.map(validHistoryIdentity) ?? true,
              ["img", "vid", "cmd"].contains(pipeline),
              observed_records.map({ $0 >= committed_records }) ?? true else { return false }
        if state == "committed" { return observed_records == committed_records && diagnostic == nil }
        return state == "failed" && diagnostic.map {
            !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && $0.utf8.count <= 16 * 1024
        } == true
    }

    var detailText: String {
        var lines = [localized(state == "committed" ? "history.output_storage.committed" : "history.output_storage.failed"),
                     localized(capture_complete ? "history.output_storage.capture_complete" : "history.output_storage.capture_incomplete"),
                     localized("history.output_storage.counts", observed_records.map(String.init) ?? localized("result.unknown"),
                               String(committed_records), String(committed_utf8_bytes))]
        if let diagnostic { lines.append(diagnostic) }
        return lines.joined(separator: "\n")
    }
}

private struct HistoryRecord: Decodable {
    let ts: String
    let event: String
}

private struct HistorySourceSet: Decodable, Hashable {
    let schema_version: Int
    let source_root: String
    let file_count: Int
    let content_blake3: String

    static func == (left: Self, right: Self) -> Bool {
        left.source_root.utf8.elementsEqual(right.source_root.utf8)
            && left.schema_version == right.schema_version && left.file_count == right.file_count
            && left.content_blake3 == right.content_blake3
    }

    func hash(into hasher: inout Hasher) {
        hasher.combine(Data(source_root.utf8))
        hasher.combine(schema_version)
        hasher.combine(file_count)
        hasher.combine(content_blake3)
    }

    func matches(_ context: HistoryContext) -> Bool {
        schema_version == 1 && context.run_id.map(validHistoryIdentity) == true
            && (context.checkpointedMedia || ["auto", "images", "videos", "fast-vid-gif", "fast-vid-hevc-mov", "fast-vid-apple-vid", "fast-vid-distribution-vid"].contains(context.mode)) && context.dry_run != true
            && context.retry != true && context.inputs.count == 1
            && source_root.hasPrefix("/") && !source_root.contains("\0")
            && context.inputs.first.map {
                URL(fileURLWithPath: $0).standardizedFileURL.path.utf8.elementsEqual(
                    URL(fileURLWithPath: source_root).standardizedFileURL.path.utf8)
            } == true
            && file_count > 0 && content_blake3.utf8.count == 64
            && content_blake3.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
    }
}

private struct HistoryEntry {
    let id: String
    let stamp: String
    let audit: URL
    var timestamp: String
    var context: HistoryContext?
    var summary: HistorySummary?
    var verification: HistoryVerification?
    var outputCleanups: [OutputCleanupReceipt] = []
    var outputCleanupInvalid = false
    var cleanupRecovery: FastImgCleanupRecoveryResult?
    var cleanupRecoveryInvalid = false
    fileprivate var historicalOutputCleanup: HistoricalOutputCleanup?
    fileprivate var historicalOutputCleanupInvalid = false
    var fastDeliveries: [FastImgDeliveryReceipt] = []
    var fastDeliveryInvalid = false
    var failedRetryRequest: FastImgRetryReference?
    var failedRetryReused: FastImgRetryReference?
    var failedRetryFinalized: FastImgRetryReference?
    var failedRetryInvalid = false
    var inputPlan: HistoryInputPlan?
    var filePlans: [String: HistoryFilePlan] = [:]
    var filePlanSources = Set<Data>()
    // Pre-nullable launcher versions wrote -1 for signalled children. Aggregate summaries have no invocation ID.
    var legacySignalSummaryRows: [String: Int] = [:]
    func hasUniqueSignalledWorker(_ pipeline: String) -> Bool {
        guard let context, let run = context.run_id, !context.dry_run, !historyRecordsIncomplete,
              !invocationEvidenceInvalid, !workerExecutionEvidenceInvalid else { return false }
        let action: String
        switch (context.mode, pipeline) {
        case ("auto", "img"), ("auto", "vid"), ("images", "img"), ("videos", "vid"): action = "run"
        case ("fast-img", "img"): action = "fast-img"
        case ("restore-jpeg", "img"): action = "restore-jpeg"
        default: return false
        }
        let requests = invocations.filter { $0.pipeline == pipeline }
        guard requests.count == 1, let request = requests.first, request.run_id == run, request.arguments.first == action,
              let process = workerExecutions[request.invocation_id], process.count == 2,
              process[0].state == "spawned", process[1].state == "exited",
              process[0].pid == process[1].pid, process[1].exit_code == nil, process[1].signal != nil else { return false }
        return true
    }
    var exportableSignalSizeIssue: Bool {
        guard let summary, summary.sizeInvalid, summary.size == nil, issues == [localized("history.space.invalid")],
              finished.map({ ["failed", "cancelled"].contains($0.outcome) }) == true,
              !hasOutputStorageAttention, !hasCleanupAttention, !fastDeliveryInvalid, !failedRetryInvalid else { return false }
        return [("img", summary.img), ("vid", summary.vid)].contains { pipeline, media in
            media.active && media.exit_code == nil && hasUniqueSignalledWorker(pipeline)
        }
    }
    var fileQueueScope: HistoryFileQueueScope?
    var expectedFilePlanCount: Int?
    var fileQueueStop: HistoryFileQueueStop?
    var rejectedBeforeSpawn: Set<String> = []
    func executionWithoutPIDText(_ id: String) -> String {
        if contradictoryFields.contains("file_admission") || workerExecutionEvidenceInvalid {
            return localized("history.worker.execution.invalid")
        }
        guard rejectedBeforeSpawn.contains(id) else { return localized("history.worker.execution.unknown") }
        guard !historyRecordsIncomplete, finished?.outcome != "completed", !invocationEvidenceInvalid,
              !contradictoryFields.contains("file_plan"), !contradictoryFields.contains("file_queue_stop") else {
            return localized("history.worker.execution.invalid")
        }
        return localized("history.worker.execution.rejected_before_spawn")
    }
    var historyRecordsIncomplete = false
    var fileQueueCounts: HistoryFileQueueCounts? {
        if contradictoryFields.contains("file_plan") || contradictoryFields.contains("file_admission") { return .invalid }
        guard !filePlans.isEmpty else { return contradictoryFields.contains("file_queue_stop") ? .invalid : nil }
        guard !invocationEvidenceInvalid, !workerExecutionEvidenceInvalid,
              !contradictoryFields.contains("file_queue_stop") else { return .invalid }
        let started = workerExecutions.filter { filePlans[$0.key] != nil && $0.value.first?.state == "spawned" }.count
        guard !historyRecordsIncomplete, expectedFilePlanCount == filePlans.count else {
            return .partial(observed: filePlans.count, started: started)
        }
        let notStarted = rejectedBeforeSpawn.count + (fileQueueStop.map { $0.queue_total - $0.first_index } ?? 0)
        guard started + notStarted <= filePlans.count, notStarted == 0 || finished?.outcome != "completed" else { return .invalid }
        return .confirmed(total: filePlans.count, started: started, notStarted: notStarted, unknown: filePlans.count - started - notStarted)
    }
    var sourceSet: HistorySourceSet?
    var repeatGroup: HistorySourceSet? {
        guard !legacy, finished != nil, let context, let sourceSet, sourceSet.matches(context) else { return nil }
        return sourceSet
    }
    var inputVerifications: [String: HistoryVerification] = [:]
    var configSnapshots: [HistoryConfigSnapshot] = []
    var configSet: Set<HistoryConfigSnapshot> = []
    var configInvocationCount = 0
    var configMarkerSeen = false
    var configEvidenceInvalid = false
    var invocations: [HistoryInvocation] = []
    var invocationConfigs: [String: HistoryConfigSnapshot] = [:]
    var invocationEvidenceInvalid = false
    var workerExecutions: [String: [HistoryWorkerExecution]] = [:]
    var workerExecutionEvidenceInvalid = false
    var outputStorage: [String: HistoryOutputStorage] = [:]
    var invalidOutputStorageInvocations: Set<String> = []
    var unboundOutputStorageInvalid = false
    var finished: HistoryFinished?
    var legacy = false
    var legacyEnded = false
    var issues: [String] = []
    var logs: [URL] = []
    var contradictoryFields: Set<String> = []
    var outputUpperSequence: Int64?

    var hasStoredOutput: Bool { audit.lastPathComponent == "history.sqlite3" && context?.output_sequence != nil }
    var outputEndSource: String {
        if finished?.output_sequence != nil { return "terminal_boundary" }
        return outputUpperSequence != nil ? "next_batch_boundary" : "snapshot_only"
    }
    func outputStorageText(for invocation: String) -> String {
        if invocationEvidenceInvalid || invalidOutputStorageInvocations.contains(invocation) {
            return localized("history.output_storage.invalid")
        }
        return outputStorage[invocation]?.detailText ?? localized("history.output_storage.not_recorded")
    }
    var isRestoreJpeg: Bool { context?.mode == "restore-jpeg" }
    var modeLabel: String? { isRestoreJpeg ? localized("operation.restore_jpeg") : context?.mode }

    var outputPaths: String? {
        if let failedRetryRequest { return failedRetryRequest.childWorkingCopy }
        if let inputPlan {
            let outputs = inputPlan.inputs.compactMap(\.output)
            return outputs.isEmpty ? nil : outputs.joined(separator: "\n")
        }
        return verification?.output_path ?? context?.output
    }

    mutating func aggregateInputVerification() {
        guard let inputPlan else { return }
        verification = nil
        guard context?.dry_run == false, issues.isEmpty, !contradictoryFields.contains("verification"),
              !contradictoryFields.contains("input_plan") else { return }
        let required = inputPlan.inputs.filter(\.requires_verification)
        guard !required.isEmpty else { return }
        let receipts = required.compactMap { inputVerifications[$0.source] }
        guard receipts.count == required.count else {
            issues.append(localized("history.status.incomplete")); return
        }
        // Single-file inputs have worker gates, not directory-inventory receipts.
        guard required.count == inputPlan.inputs.count else { return }
        var totals = Array(repeating: 0, count: 7)
        var warnings = false
        var mismatch = false
        var explained = false
        for receipt in receipts {
            let status = receipt.count_status ?? ""
            let matches = status == "MATCH" || (status.hasPrefix("MATCH (") && status.hasSuffix(")"))
            let mismatches = status == "MISMATCH" || (status.hasPrefix("MISMATCH (") && status.hasSuffix(")"))
            let explains = status == "EXPLAINED" || (status.hasPrefix("EXPLAINED (") && status.hasSuffix(")"))
            guard matches || mismatches || explains else {
                issues.append(localized("history.status.incomplete")); return
            }
            warnings = warnings || receipt.has_warnings || receipt.issue_count > 0 || mismatches
            mismatch = mismatch || mismatches
            explained = explained || explains
            for (index, value) in [receipt.issue_count, receipt.source_count, receipt.optimized_count,
                                   receipt.skipped_count, receipt.failed_count, receipt.source_remaining_count,
                                   receipt.verified_deleted_count].enumerated() {
                let sum = totals[index].addingReportingOverflow(value)
                guard !sum.overflow else {
                    contradictoryFields.insert("verification")
                    issues.append(localized("history.status.incomplete")); return
                }
                totals[index] = sum.partialValue
            }
        }
        if receipts.count == 1 {
            verification = receipts[0]
        } else {
            verification = HistoryVerification(schema_version: 1, has_warnings: warnings,
                issue_count: totals[0], source_count: totals[1], optimized_count: totals[2],
                skipped_count: totals[3], failed_count: totals[4], source_remaining_count: totals[5],
                verified_deleted_count: totals[6], count_status: mismatch ? "MISMATCH" : explained ? "EXPLAINED" : "MATCH",
                source_path: nil, output_path: nil)
        }
    }

    private var singleFastMedia: HistoryMedia? {
        guard let summary, let key = singleFastCountKey(videoStrategy: context?.fastVideo == true,
                imageActive: summary.img.active, videoActive: summary.vid.active) else { return nil }
        return key == "img" ? summary.img : summary.vid
    }

    var mediaForDisplay: [(String, HistoryMedia?)] {
        if context?.fastVideo == true, summary?.img.active == true, summary?.vid.active == false {
            return [("img", summary?.vid), ("vid", summary?.img)]
        }
        return [("img", summary?.img), ("vid", summary?.vid)]
    }

    var ignoredByImageWorker: Int? {
        context?.fastVideo == true ? singleFastMedia?.ignored : summary?.img.ignored
    }

    var hasProcessorError: Bool {
        [summary?.img, summary?.vid].compactMap { $0 }.contains { $0.active && ($0.exit_code ?? 0) != 0 }
    }
    var hasFailures: Bool {
        (summary?.img.failed ?? 0) > 0 || (summary?.vid.failed ?? 0) > 0
            || hasProcessorError
    }
    var hasVerificationFailure: Bool {
        (summary?.integrity.issue_count ?? 0) > 0
            || (verification?.issue_count ?? 0) > 0 || verification?.count_status?.hasPrefix("MISMATCH") == true
            || inputVerifications.values.contains {
                $0.issue_count > 0 || $0.count_status?.hasPrefix("MISMATCH") == true
            }
    }
    var hasVerificationWarnings: Bool {
        verification?.has_warnings == true || verification?.count_status?.hasPrefix("MISMATCH") == true
            || (verification?.issue_count ?? 0) > 0
            || inputVerifications.values.contains { $0.has_warnings || $0.issue_count > 0 || $0.count_status?.hasPrefix("MISMATCH") == true }
            || (summary?.integrity.issue_count ?? 0) > 0 || summary?.integrity.state == "WARNINGS"
    }
    var hasPending: Bool { (summary?.img.unprocessed ?? 0) > 0 || (summary?.vid.unprocessed ?? 0) > 0 }
    var failedRetrySelection: FastImgFailedRetrySelection? {
        guard !legacy, issues.isEmpty, contradictoryFields.isEmpty, !fastDeliveryInvalid, !failedRetryInvalid,
              !hasVerificationFailure, let context, context.checkpointedMedia, !context.dry_run,
              context.inputs.count == 1, let source = context.inputs.first,
              finished?.outcome == "failed" || finished?.outcome == "completed",
              let media = singleFastMedia, media.complete, media.failed.map({ $0 > 0 }) == true,
              media.unprocessed == 0, fastDeliveries.count == 1,
              let receipt = fastDeliveries.first, receipt.failed == media.failed,
              receipt.allFailedSourcesEligibleForRetry, receipt.primaryCleanupComplete, receipt.finalizationError == nil,
              let output = outputPaths, FastImgFailedRetryAvailable.path(output),
              let invocation = invocations.first(where: { $0.pipeline == "img" }),
              let strategyIndex = invocation.arguments.firstIndex(of: "--strategy"),
              invocation.arguments.indices.contains(strategyIndex + 1),
              context.matches(strategy: invocation.arguments[strategyIndex + 1]) else { return nil }
        return FastImgFailedRetrySelection(sourceDirectory: source, parentWorkingCopy: output,
            strategy: invocation.arguments[strategyIndex + 1], shortestPath: context.shortest_path,
            archive: invocation.arguments.contains("--archive"))
    }
    var recoveryCleanupReceipt: FastImgCleanupRecoveryResult? {
        guard !legacy, !cleanupRecoveryInvalid, !outputCleanupInvalid, !fastDeliveryInvalid,
              issues.isEmpty, contradictoryFields.isEmpty, let receipt = cleanupRecovery,
              let context, context.checkpointedMedia, context.shortest_path, !context.dry_run,
              !context.in_place, context.retry == true || context.resume == true, context.inputs.count == 1,
              context.run_id == receipt.run_id,
              finished?.completed_with_file_errors != true,
              FastImgDeliveryReceipt.samePath(context.inputs.first, receipt.source_path),
              FastImgDeliveryReceipt.samePath(context.output, receipt.output_path),
              inputPlan == nil, inputVerifications.isEmpty, failedRetryRequest == nil, fastDeliveries.isEmpty,
              !invocationEvidenceInvalid, !workerExecutionEvidenceInvalid, invocations.isEmpty, workerExecutions.isEmpty,
              summary.map({ $0.valid && !$0.img.active && !$0.vid.active }) ?? true,
              outputCleanups.count == 1, let output = outputCleanups.first,
              receipt.matches(output),
              let finished, ["completed", "failed"].contains(finished.outcome) else { return nil }
        if let verification {
            guard verification.valid,
                  FastImgDeliveryReceipt.samePath(verification.source_path, receipt.source_path),
                  FastImgDeliveryReceipt.samePath(verification.output_path, receipt.output_path) else { return nil }
            let confirmed = !verification.has_warnings && verification.issue_count == 0
                && verification.count_status == "MATCH" && verification.source_remaining_count == 0
                && verification.skipped_count == 0 && verification.failed_count == 0
            guard confirmed == receipt.verified else { return nil }
        } else if receipt.verified { return nil }
        if receipt.expectsCleanExit {
            guard finished.outcome == "completed", finished.error == nil else { return nil }
        } else {
            guard finished.outcome == "failed", finished.error?.isEmpty == false else { return nil }
        }
        return receipt
    }

    var cleanupRecoverySelection: FastImgCleanupRecoverySelection? {
        func selection(_ source: String, _ output: String, _ strategy: String) -> FastImgCleanupRecoverySelection? {
            guard validFastImgCleanupPath(source), validFastImgCleanupPath(output),
                  !FastImgDeliveryReceipt.samePath(source, output), context?.matches(strategy: strategy) == true else { return nil }
            let value = FastImgCleanupRecoverySelection(sourceDirectory: source, workingCopy: output, strategy: strategy)
            return value.sourceIsAbsent ? value : nil
        }

        if let receipt = recoveryCleanupReceipt, ["residual", "failed", "verification_blocked"].contains(receipt.outcome) {
            return selection(receipt.source_path, receipt.output_path, receipt.strategy)
        }
        guard cleanupRecovery == nil, !cleanupRecoveryInvalid, !legacy, issues.isEmpty, contradictoryFields.isEmpty,
              !fastDeliveryInvalid, !outputCleanupInvalid, !failedRetryInvalid, failedRetryRequest == nil,
              !invocationEvidenceInvalid, !workerExecutionEvidenceInvalid, inputPlan == nil,
              let context, context.checkpointedMedia, context.shortest_path, !context.dry_run, !context.in_place,
              context.inputs.count == 1, let source = context.inputs.first, let run = context.run_id,
              let finished, finished.completed_with_file_errors != true,
              fastDeliveries.count == 1, let delivery = fastDeliveries.first, delivery.isValid,
              delivery.primaryCleanupComplete, delivery.primaryVerificationComplete == true,
              delivery.succeeded > 0, delivery.photosVerified > 0, delivery.failed == 0, delivery.skipped == 0,
              delivery.unprocessed == 0, delivery.finalizationError == nil, delivery.sourceRetained == 0,
              FastImgDeliveryReceipt.samePath(delivery.sourceDirectory, source), let output = delivery.outputDirectory,
              context.output.map({ FastImgDeliveryReceipt.samePath($0, output) }) ?? true,
              outputCleanups.count == 1, let cleanup = outputCleanups.first, cleanup.run_id == run,
              cleanup.needsAttention, FastImgDeliveryReceipt.samePath(cleanup.output_path, output),
              (finished.outcome == "completed" && finished.error == nil)
                || (finished.outcome == "failed" && finished.error?.isEmpty == false
                    && ["failed", "verification_blocked"].contains(cleanup.outcome)),
              verification.map({ FastImgDeliveryReceipt.samePath($0.source_path, source)
                  && FastImgDeliveryReceipt.samePath($0.output_path, output) }) ?? true,
              invocations.count == 1, let invocation = invocations.first, invocation.pipeline == "img",
              !invocation.arguments.contains(where: { $0 == "--retry-failed" || $0.hasPrefix("--retry-failed=")
                  || $0 == "--retry-failed-parent" || $0.hasPrefix("--retry-failed-parent=") }),
              invocation.arguments.filter({ $0 == "--strategy" }).count == 1,
              let index = invocation.arguments.firstIndex(of: "--strategy"),
              invocation.arguments.indices.contains(index + 1) else { return nil }
        return selection(source, output, invocation.arguments[index + 1])
    }

    var hasValidRetryReuse: Bool {
        failedRetryReused != nil && hasValidRetryOutcome
    }
    var hasValidRetryFinalization: Bool {
        failedRetryFinalized != nil && hasValidRetryOutcome
    }
    var retryOutcomeReference: FastImgRetryReference? {
        guard failedRetryReused == nil || failedRetryFinalized == nil else { return nil }
        return failedRetryFinalized ?? failedRetryReused
    }
    private var hasValidRetryOutcome: Bool {
        guard !failedRetryInvalid, issues.isEmpty, contradictoryFields.isEmpty,
              let request = failedRetryRequest, let reused = retryOutcomeReference, request.sameRequest(as: reused),
              let context, context.checkpointedMedia, !context.dry_run, context.run_id == reused.runId,
              context.inputs.count == 1, reused.matchesInput(context.inputs.first),
              context.shortest_path == (reused.deliveryIntent.kind == "photos"),
              let outputStart = context.output_sequence, let outputEnd = finished?.output_sequence,
              outputStart >= 0, outputEnd >= outputStart,
              finished?.outcome == "completed", finished?.error == nil, let summary, summary.valid,
              summary.integrity.state == nil, summary.integrity.issue_count == nil, summary.size == nil,
              !summary.sizeInvalid, fastDeliveries.isEmpty, !fastDeliveryInvalid,
              outputCleanups.isEmpty, !outputCleanupInvalid, verification == nil, inputVerifications.isEmpty,
              !workerExecutionEvidenceInvalid, !invocationEvidenceInvalid, workerExecutions.count == 1, invocations.count == 1,
              invocations.first?.pipeline == "img",
              invocations.first.map({ $0.arguments.contains("--retry-failed") || $0.arguments.contains("--retry") }) == true,
              workerExecutions.values.allSatisfy({ $0.last?.state == "exited" && $0.last?.signal == nil && $0.last?.exit_code == 0 })
        else { return false }
        guard !(summary.img.active && summary.vid.active), !summary.vid.active || context.fastVideo else { return false }
        return [summary.img, summary.vid].allSatisfy { media in
            guard media.active else { return true }
            guard media.complete else { return false }
            let counts: [Int?] = [media.succeeded, media.skipped, media.failed,
                                  media.ignored, media.unprocessed, media.exit_code]
            return counts.allSatisfy { $0 == 0 }
        }
    }
    var deliveryIsDeferred: Bool {
        guard !legacy, issues.isEmpty, contradictoryFields.isEmpty, !fastDeliveryInvalid,
              finished?.photos_quarantine_blocked == nil,
              !workerExecutionEvidenceInvalid, !invocationEvidenceInvalid,
              workerExecutions.values.allSatisfy({ $0.last?.state == "exited" && $0.last?.signal == nil && $0.last?.exit_code == 2 }),
              !hasVerificationFailure, context?.dry_run == false, context?.checkpointedMedia == true,
              context?.inputs.count == 1, inputPlan == nil,
              context?.shortest_path == true, let summary, summary.valid, let media = singleFastMedia, media.complete,
              summary.integrity.state == nil || ["CLEAN", "WARNINGS"].contains(summary.integrity.state!),
              media.exit_code == 2, fastDeliveries.count == 1,
              fastDeliveries.contains(where: \.isDeferred),
               finished?.completed_with_file_errors != true,
               finished?.outcome == "failed", finished?.error == "fast-img exited with code 2",
              media.unprocessed == processingCountTotal(fastDeliveries.map(\.unprocessed)),
              fastDeliveries.allSatisfy({ $0.isDeferred && $0.sourceRetained != nil && $0.retentionUnknownReason == nil
                  && $0.failedSourcesVerified == $0.failed && $0.failedSourcesRetained == $0.failed
                  && $0.failedSourceVerificationError == nil }) else { return false }
        let counts = [media.succeeded, media.skipped, media.failed, media.ignored]
        return (0..<4).allSatisfy { index in counts[index] == processingCountTotal(fastDeliveries.map { $0.counts[index] }) }
    }
    var confirmedPhotosQuarantine: Int? {
        guard !legacy, issues.isEmpty, contradictoryFields.isEmpty, !hasVerificationFailure,
              !fastDeliveryInvalid, !outputCleanupInvalid,
              !workerExecutionEvidenceInvalid, !invocationEvidenceInvalid,
              context?.checkpointedMedia == true, context?.dry_run == false, context?.shortest_path == true,
              context?.inputs.count == 1, inputPlan == nil,
              verification == nil, inputVerifications.isEmpty,
              finished?.outcome == "failed", finished?.completed_with_file_errors != true,
              let count = finished?.photos_quarantine_blocked,
              let summary, summary.valid, let media = singleFastMedia, media.complete, media.exit_code == 2,
              summary.integrity.state == nil || summary.integrity.state == "CLEAN",
              workerExecutions.values.allSatisfy({ $0.last?.state == "exited"
                  && $0.last?.signal == nil && $0.last?.exit_code == 2 }),
              fastDeliveries.count == 1, let receipt = fastDeliveries.first, receipt.photosQuarantineBlocked == count,
              media.unprocessed == receipt.unprocessed, receipt.hasBlockedOutputCleanup(outputCleanups),
              [media.succeeded, media.skipped, media.failed, media.ignored] == receipt.counts
        else { return nil }
        return count
    }
    var localOriginalInspectionWithFileErrors: Bool {
        guard !legacy, issues.isEmpty, contradictoryFields.isEmpty, !hasVerificationFailure,
              !workerExecutionEvidenceInvalid, !invocationEvidenceInvalid, !fastDeliveryInvalid, !outputCleanupInvalid,
              let context, context.fastVideo, !context.shortest_path, !context.in_place,
              !context.dry_run, context.output == nil, context.inputs.count == 1,
              fastDeliveries.isEmpty, outputCleanups.isEmpty, verification == nil, inputVerifications.isEmpty,
              finished?.outcome == "failed", finished?.completed_with_file_errors == true,
              let summary, summary.valid, let media = singleFastMedia, media.complete,
              media.exit_code == 1, media.unprocessed == 0, let succeeded = media.succeeded, succeeded >= 0,
              let failed = media.failed, failed > 0,
              invocations.count == 1, let invocation = invocations.first, invocation.pipeline == "img",
              let run = context.run_id, invocation.run_id == run,
              invocation.arguments.starts(with: ["fast-img", "--strategy", String(context.mode.dropFirst("fast-vid-".count))]),
              !invocation.arguments.dropLast(2).contains("--shortest-path"),
              invocation.arguments.suffix(2).elementsEqual(["--", context.inputs[0]]),
              let exited = workerExecutions[invocation.invocation_id]?.last,
              exited.state == "exited", exited.exit_code == 1, exited.signal == nil else { return false }
        return true
    }
    var retainedOnlySourceCount: Int? {
        guard !legacy, issues.isEmpty, contradictoryFields.isEmpty,
              !fastDeliveryInvalid, !outputCleanupInvalid, !hasVerificationFailure,
              !workerExecutionEvidenceInvalid, !invocationEvidenceInvalid,
              context?.checkpointedMedia == true, context?.dry_run == false,
              finished?.completed_with_file_errors == true, finished?.outcome == "failed",
              let summary, summary.valid, let media = singleFastMedia, media.complete,
              media.exit_code == 1, media.unprocessed == 0,
              !fastDeliveries.isEmpty, fastDeliveries.count == context?.inputs.count,
              fastDeliveries.allSatisfy(\.isRetainedOnly),
              workerExecutions.values.allSatisfy({ $0.last?.state == "exited"
                  && $0.last?.signal == nil && $0.last?.exit_code == 1 }),
              fastDeliveries.allSatisfy({ report in
                  outputCleanups.contains { $0.outcome == "not_requested"
                      && FastImgDeliveryReceipt.samePath($0.output_path, report.outputDirectory) }
              }) else { return nil }
        let counts = [media.succeeded, media.skipped, media.failed, media.ignored]
        guard (0..<4).allSatisfy({ index in
            counts[index] == processingCountTotal(fastDeliveries.map { $0.counts[index] })
        }) else { return nil }
        return processingCountTotal(fastDeliveries.map(\.sourceRetained))
    }
    var hasMixedDeliveryFacts: Bool {
        guard !legacy, issues.isEmpty, contradictoryFields.isEmpty, !hasVerificationFailure,
              !fastDeliveryInvalid, !outputCleanupInvalid, !workerExecutionEvidenceInvalid, !invocationEvidenceInvalid,
              context?.checkpointedMedia == true, context?.dry_run == false, context?.shortest_path == true,
              context?.inputs.count == 1, let summary, summary.valid, let media = singleFastMedia, media.complete,
              media.exit_code == 1, media.unprocessed == 0,
              summary.integrity.state.map({ ["CLEAN", "WARNINGS"].contains($0) }) ?? true,
              let finished, finished.outcome == "failed", finished.verification_unavailable == nil,
              finished.photos_quarantine_blocked == nil,
              finished.completed_with_file_errors == true || finished.error == "fast-img exited with code 1",
              fastDeliveries.count == 1, let receipt = fastDeliveries.first, receipt.hasMixedDeliveryFacts,
              FastImgDeliveryReceipt.samePath(receipt.sourceDirectory, context?.inputs.first),
              context?.output.map({ FastImgDeliveryReceipt.samePath($0, receipt.outputDirectory) }) ?? true,
              outputCleanups.count == 1, receipt.hasBlockedOutputCleanup(outputCleanups),
              workerExecutions.values.allSatisfy({ $0.last?.state == "exited" && $0.last?.signal == nil && $0.last?.exit_code == 1 }),
              [media.succeeded, media.skipped, media.failed, media.ignored] == receipt.counts
        else { return false }
        return true
    }
    var hasPartialSuccess: Bool {
        guard !legacy, issues.isEmpty, contradictoryFields.isEmpty, !hasVerificationFailure, context?.dry_run == false,
              let summary, summary.valid, let media = singleFastMedia, media.complete, !hasPending,
              context?.checkpointedMedia == true, context?.inputs.count == 1,
              media.exit_code == 1, let failed = media.failed, failed > 0,
              let verification, verification.issue_count == 0, verification.failed_count == failed,
              verification.failed_sources_verified == failed, verification.primary_cleanup_complete == true,
              verification.source_path == context?.inputs.first,
              let output = verification.output_path, output.hasPrefix("/"),
              context?.output.map({ $0 == output }) ?? true,
              let countStatus = verification.count_status,
              countStatus == "MATCH" || countStatus == "EXPLAINED"
                || ((countStatus.hasPrefix("MATCH (") || countStatus.hasPrefix("EXPLAINED (")) && countStatus.hasSuffix(")")),
              let finished,
              (finished.outcome == "completed" && finished.error == nil)
                || (finished.outcome == "failed" && (finished.completed_with_file_errors == true
                    || finished.error == "fast-img exited with code 1")) else { return false }
        return hasPartialProcessingSuccess(succeeded: [media.succeeded], failed: [media.failed],
                                           countsComplete: true)
    }
    // A state write can fail before the directory verifier records an output. Only
    // use the observed worker's output to explain a blocked cleanup, never to authorize one.
    var interruptedStorageDelivery: FastImgDeliveryReceipt? {
        guard !legacy, issues.isEmpty, contradictoryFields.isEmpty, !fastDeliveryInvalid,
              !failedRetryInvalid, !invocationEvidenceInvalid, !workerExecutionEvidenceInvalid,
              let context, context.checkpointedMedia, context.shortest_path, !context.dry_run,
              let run = context.run_id, context.inputs.count == 1, let source = context.inputs.first,
              inputPlan == nil, fastDeliveries.count == 1, let receipt = fastDeliveries.first,
              !receipt.primaryCleanupComplete, let error = receipt.finalizationError, isReceiptStorageFailure(error),
              let output = receipt.outputDirectory, FastImgDeliveryReceipt.absolute(output),
              !FastImgDeliveryReceipt.samePath(source, output),
              FastImgDeliveryReceipt.samePath(source, receipt.sourceDirectory),
              context.output.map({ FastImgDeliveryReceipt.samePath($0, output) }) ?? true,
              verification?.output_path.map({ FastImgDeliveryReceipt.samePath($0, output) }) ?? true,
              let summary, summary.valid, let media = singleFastMedia, media.complete,
              [media.succeeded, media.skipped, media.failed, media.ignored] == receipt.counts,
              media.unprocessed == receipt.unprocessed, let code = media.exit_code, code != 0,
              finished?.outcome == "failed", invocations.count == 1, let launch = invocations.first,
              launch.run_id == run, launch.pipeline == "img", launch.arguments.first == "fast-img",
              FastImgDeliveryReceipt.samePath(launch.arguments.dropFirst().first, source),
              let exit = workerExecutions[launch.invocation_id]?.last, exit.state == "exited",
              exit.run_id == run, exit.exit_code.map(Int.init) == code, exit.signal == nil else { return nil }
        let args = launch.arguments.prefix(while: { $0 != "--" })
        func value(_ flag: String) -> String? {
            guard let index = args.firstIndex(of: flag), index == args.lastIndex(of: flag),
                  args.indices.contains(index + 1) else { return nil }
            return args[index + 1]
        }
        guard args.contains("--shortest-path"), let strategy = value("--strategy"), context.matches(strategy: strategy),
              FastImgDeliveryReceipt.samePath(value("--output"), output) else { return nil }
        if let request = failedRetryRequest {
            guard args.contains("--retry-failed"), request.strategy == strategy,
                  FastImgDeliveryReceipt.samePath(value("--retry-failed-parent"), request.parentWorkingCopy),
                  FastImgDeliveryReceipt.samePath(request.childWorkingCopy, output) else { return nil }
        } else if args.contains("--retry-failed") { return nil }
        return receipt
    }

    var independentVerificationUnavailable: IndependentVerificationUnavailable? {
        guard !hasVerificationFailure, issues.isEmpty, contradictoryFields.isEmpty,
              verification == nil, inputVerifications.isEmpty, summary?.integrity.state == nil,
              !outputCleanupInvalid, let context, let run = context.run_id,
              outputCleanups.count == 1, let cleanup = outputCleanups.first,
              cleanup.run_id == run && cleanup.outcome == (context.shortest_path ? "verification_blocked" : "not_requested") else { return nil }
        return finished?.verification_unavailable
    }

    // A single file worker reports its containing directory. Bind it to the selected file
    // through this run's independent verifier and child invocation before accepting the receipt.
    func verifiedSingleFileDelivery(_ receipt: FastImgDeliveryReceipt) -> Bool {
        guard !legacy, issues.isEmpty, contradictoryFields.isEmpty, inputPlan == nil, inputVerifications.isEmpty,
              let context, let runID = context.run_id, context.checkpointedMedia, !context.dry_run,
              context.inputs.count == 1, let selected = context.inputs.first, FastImgDeliveryReceipt.absolute(selected),
              FastImgDeliveryReceipt.samePath((selected as NSString).deletingLastPathComponent, receipt.sourceDirectory),
              !invocationEvidenceInvalid, !workerExecutionEvidenceInvalid, invocations.count == 1,
              let launch = invocations.first, launch.run_id == runID, launch.pipeline == "img",
              launch.arguments.first == "fast-img", FastImgDeliveryReceipt.samePath(launch.arguments.dropFirst().first, selected),
              workerExecutions.count == 1, let exit = workerExecutions[launch.invocation_id]?.last,
              exit.state == "exited", exit.exit_code == 0, exit.signal == nil,
              let proof = verification, proof.valid, !proof.has_warnings, proof.issue_count == 0,
              proof.count_status == "MATCH", proof.source_count == 1, proof.failed_count == 0,
              FastImgDeliveryReceipt.samePath(proof.source_path, selected),
              FastImgDeliveryReceipt.samePath(proof.output_path, receipt.outputDirectory),
              receipt.primaryVerificationComplete == true, receipt.primaryCleanupComplete,
              receipt.unprocessed == 0, receipt.failed == 0, receipt.ignored == 0,
              proof.optimized_count == receipt.succeeded, proof.skipped_count == receipt.skipped else { return false }
        return processingCountTotal([receipt.succeeded, receipt.skipped]) == 1
    }

    var hasConfirmedEmptyDiscovery: Bool {
        guard !legacy, issues.isEmpty, contradictoryFields.isEmpty,
              let context, context.checkpointedMedia, !context.dry_run, context.inputs.count == 1,
              finished?.outcome == "completed", finished?.error == nil, let runID = context.run_id,
              let summary, summary.valid, let media = singleFastMedia, media.complete, media.exit_code == 0,
              summary.integrity.state == nil, summary.integrity.issue_count == nil,
              verification == nil, inputVerifications.isEmpty, !outputCleanupInvalid,
              !fastDeliveryInvalid, fastDeliveries.count == 1, let receipt = fastDeliveries.first,
              !workerExecutionEvidenceInvalid, !invocationEvidenceInvalid,
              invocations.count == 1, let invocation = invocations.first, invocation.pipeline == "img",
              invocation.run_id == runID, workerExecutions.count == 1,
              let exit = workerExecutions[invocation.invocation_id]?.last, exit.state == "exited",
              exit.run_id == runID, exit.exit_code == 0, exit.signal == nil else { return false }
        return receipt.confirmsEmptyDiscovery(counts: [media.succeeded, media.skipped, media.failed, media.ignored],
            pending: media.unprocessed, selection: context.inputs.first, runID: runID, cleanups: outputCleanups)
    }

    var statusKey: String {
        if context?.fastVideo == true, summary?.img.active == true, summary?.vid.active == true { return "result.unconfirmed" }
        if let receipt = recoveryCleanupReceipt { return "cleanup.recovery.\(receipt.outcome)" }
        if cleanupRecovery != nil || cleanupRecoveryInvalid {
            return finished?.outcome == "cancelled" ? "cleanup.recovery.stopped" : "cleanup.recovery.unconfirmed"
        }
        if hasVerificationFailure { return "result.unconfirmed" }
        if finished?.outcome == "cancelled" { return "history.status.cancelled" }
        if independentVerificationUnavailable != nil { return "result.independent_verification.title" }
        if hasConfirmedEmptyDiscovery { return "result.no_eligible_sources" }
        if fastDeliveries.contains(where: \.hasEmptyDiscovery) { return "result.unconfirmed" }
        if hasValidRetryFinalization { return "retry.finalized.title" }
        if hasValidRetryReuse { return "retry.reused.title" }
        if confirmedPhotosQuarantine != nil { return "result.final_photos_quarantine_title" }
        if deliveryIsDeferred { return "result.delivery_deferred" }
        if hasPartialSuccess || hasMixedDeliveryFacts { return "history.status.partial" }
        if retainedOnlySourceCount != nil || localOriginalInspectionWithFileErrors { return "history.status.file_failures" }
        if finished?.outcome == "failed", context?.shortest_path == true,
           !fastDeliveryInvalid, fastDeliveries.contains(where: { $0.finalPhotosQuarantineCount != nil }) {
            return "result.final_photos_quarantine_review"
        }
        if finished?.outcome == "failed" { return "history.status.failed" }
        if hasProcessorError { return "history.status.failed" }
        if hasFailures { return "history.status.file_failures" }
        if failedRetryReused != nil || failedRetryFinalized != nil || failedRetryInvalid { return "history.status.incomplete" }
        if legacy { return "history.status.legacy" }
        if issues.isEmpty, context?.dry_run == true, finished?.outcome == "completed" {
            return hasVerificationWarnings ? "history.status.verification_warnings" : "history.status.preview"
        }
        guard issues.isEmpty, context != nil, let summary, summary.img.complete, summary.vid.complete,
              finished?.outcome == "completed" else { return "history.status.incomplete" }
        if hasPending { return "history.status.unfinished" }
        if hasVerificationWarnings { return "history.status.verification_warnings" }
        return "history.status.completed"
    }
    var hasCleanupAttention: Bool {
        cleanupRecoveryInvalid || outputCleanupInvalid || outputCleanups.contains(where: \.needsAttention)
            || historicalOutputCleanupInvalid || historicalOutputCleanup?.needsAttention == true
    }
    func outputCleanupRecord() throws -> [String: Any] {
        let historical = try historicalOutputCleanup.map { try JSONSerialization.jsonObject(with: JSONEncoder().encode($0)) }
        return ["run_id": context?.run_id as Any? ?? NSNull(),
                "state": outputCleanupInvalid ? "inconsistent" : outputCleanups.isEmpty ? "unavailable" : "recorded",
                "receipts": outputCleanupInvalid ? [] : outputCleanups.map(\.recordedObject),
                "historical_invalid": historicalOutputCleanupInvalid, "historical": historical ?? NSNull()]
    }
    var hasOutputStorageAttention: Bool {
        unboundOutputStorageInvalid || !invalidOutputStorageInvocations.isEmpty
            || outputStorage.values.contains { $0.state == "failed" || !$0.capture_complete }
    }
    var auxiliaryAttention: String {
        [hasCleanupAttention ? localized("cleanup.attention.short") : nil,
         hasOutputStorageAttention ? localized("history.output_storage.attention") : nil]
            .compactMap { $0 }.joined(separator: " · ")
    }
    var statusLabel: String {
        let label = hasMixedDeliveryFacts && fastDeliveries.count == 1
            ? localized("result.mixed_delivery_facts", String(fastDeliveries[0].photosVerified), String(fastDeliveries[0].failed))
            : localized(statusKey)
        return label + (auxiliaryAttention.isEmpty ? "" : " · " + auxiliaryAttention)
    }
    var needsAttention: Bool {
        !["history.status.completed", "history.status.preview", "result.no_eligible_sources", "retry.reused.title", "retry.finalized.title",
          "cleanup.recovery.removed", "cleanup.recovery.already_absent"].contains(statusKey)
            || hasVerificationWarnings || hasCleanupAttention || hasOutputStorageAttention
    }
    var statusColor: NSColor {
        if context?.fastVideo == true, summary?.img.active == true, summary?.vid.active == true { return .systemRed }
        if let receipt = recoveryCleanupReceipt {
            return ["removed", "already_absent"].contains(receipt.outcome) ? .labelColor : .systemOrange
        }
        if cleanupRecovery != nil || cleanupRecoveryInvalid { return .systemOrange }
        if hasVerificationFailure { return .systemRed }
        if deliveryIsDeferred || confirmedPhotosQuarantine != nil || independentVerificationUnavailable != nil { return .systemOrange }
        if hasPartialSuccess || hasMixedDeliveryFacts || retainedOnlySourceCount != nil || localOriginalInspectionWithFileErrors { return .systemOrange }
        if finished?.outcome == "failed" || hasFailures { return .systemRed }
        return needsAttention ? .systemOrange : .labelColor
    }
    var searchable: String {
        ([stamp, timestamp, context?.mode ?? "", modeLabel ?? "", statusLabel] + (context?.inputs ?? [])
            + [context?.output ?? "", context?.backup ?? "", finished?.error ?? ""]
            + outputCleanups.flatMap { [$0.output_path, $0.outcome, $0.statusText, $0.error ?? ""] })
            .joined(separator: " ") + " " + fastDeliveries.filter(\.isDeferred).map(\.deferredDetails).joined(separator: " ")
            + " " + outputStorage.values.map(\.detailText)
            .joined(separator: " ")
    }
    var succeededLabel: String {
        if hasValidRetryReuse || hasValidRetryFinalization { return "0" }
        guard let summary else { return localized("result.unknown") }
        let active = [summary.img, summary.vid].filter(\.active)
        guard !active.isEmpty, active.allSatisfy({ $0.succeeded != nil }) else { return localized("result.unknown") }
        var total = 0
        for media in active {
            let sum = total.addingReportingOverflow(media.succeeded!)
            guard !sum.overflow else { return localized("result.unknown") }
            total = sum.partialValue
        }
        return String(total)
    }
    var sizeOutcome: String {
        if hasValidRetryFinalization { return localized("retry.finalized.counts") }
        if hasValidRetryReuse { return localized("retry.reused.counts") }
        guard !isRestoreJpeg else { return localized("history.space.not_applicable_restore") }
        guard let input = summary?.size?.input_bytes, let output = summary?.size?.output_bytes else {
            return localized("result.unknown")
        }
        if input > output { return localized("history.space.saved", Self.sizeLabel(input - output)) }
        if output > input { return localized("history.space.increased", Self.sizeLabel(output - input)) }
        return localized("history.space.unchanged")
    }
    static func sizeLabel(_ bytes: UInt64) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(bytes), countStyle: .binary) + " (\(bytes) B)"
    }
    func sizeMeasurementsComparable(to other: HistoryEntry) -> Bool {
        guard !isRestoreJpeg, !other.isRestoreJpeg,
               issues.isEmpty, other.issues.isEmpty, context?.dry_run == false, other.context?.dry_run == false,
              finished.map({ ["completed", "failed"].contains($0.outcome) }) == true,
              other.finished.map({ ["completed", "failed"].contains($0.outcome) }) == true,
              let left = summary, let right = other.summary, left.valid, right.valid,
              left.img.complete, left.vid.complete, right.img.complete, right.vid.complete,
              let leftSize = left.size, let rightSize = right.size, !left.sizeInvalid, !right.sizeInvalid,
              leftSize.input_bytes != nil, leftSize.output_bytes != nil,
              rightSize.input_bytes != nil, rightSize.output_bytes != nil else { return false }
        return leftSize.scope == rightSize.scope && left.count_scope == right.count_scope
            && mediaForDisplay.map { $0.1?.active } == other.mediaForDisplay.map { $0.1?.active }
    }
}

private struct HistoryAudit {
    let entries: [HistoryEntry]
    let hasEnd: Bool

    var evidenceWeight: Int {
        entries.reduce(0) { total, entry in
            total + (entry.context == nil ? 0 : 1) + (entry.summary == nil ? 0 : 1)
                + (entry.verification == nil ? 0 : 1) + (entry.configSnapshots.isEmpty ? 0 : 1)
                + (entry.inputPlan == nil ? 0 : 1) + entry.inputVerifications.count
                + (entry.finished == nil ? 0 : 1) + entry.fastDeliveries.count
        }
    }
}

private enum HistoryStore {
    static let maximumAuditBytes = 8 * 1024 * 1024
    static let maximumSessions = 100
    static let maximumDirectoryItems = 20_000
    static let maximumAuditsPerSession = 8
    static let maximumEntriesPerSession = 1_000
    static let maximumRecordsPerSession = 100_000
    static let maximumScanBytes = 64 * 1024 * 1024
    static let maximumOutputLines = 1_000
    static let maximumOutputBytes = 2 * 1024 * 1024
    static let maximumConfigBytes = 32 * 1024
    static let maximumConfigSnapshots = 64

    struct Output {
        struct Row {
            let sequence: Int64
            let text: String
            let diagnostic: Bool
            let pipeline: String?
            let line: String?
        }
        struct DiagnosticGroup {
            let pipeline: String?
            let phase: String?
            let severity: String
            let message: String
            var count: Int
            let firstSequence: Int64
            var lastSequence: Int64
            let firstOriginal: String
            var lastOriginal: String
        }
        private struct DiagnosticKey: Hashable {
            let pipeline: String?
            let phase: String?
            let severity: String
            let message: String

            static func == (lhs: Self, rhs: Self) -> Bool {
                lhs.pipeline == rhs.pipeline && lhs.phase == rhs.phase && lhs.severity == rhs.severity
                    && lhs.message.utf8.elementsEqual(rhs.message.utf8)
            }

            func hash(into hasher: inout Hasher) {
                hasher.combine(pipeline)
                hasher.combine(phase)
                hasher.combine(severity)
                var text = message
                text.withUTF8 { hasher.combine(bytes: UnsafeRawBufferPointer($0)) }
            }
        }
        let rows: [Row]
        let total: Int64
        let upper: Int64
        let firstOrdinal: Int64
        let issues: [String]
        var text: String { rows.map(\.text).joined(separator: "\n") }
        var shown: Int { rows.count }
        var hasOlder: Bool { shown > 0 && firstOrdinal > 1 }
        var hasNewer: Bool { shown > 0 && firstOrdinal + Int64(shown) - 1 < total }
        var diagnosticGroups: [DiagnosticGroup] {
            var accumulator = DiagnosticAccumulator()
            for row in rows { accumulator.ingest(row) }
            return accumulator.groups
        }

        struct DiagnosticAccumulator {
            private var phases: [String: PhaseLogPresentation] = [:]
            private var indices: [DiagnosticKey: Int] = [:]
            private(set) var groups: [DiagnosticGroup] = []
            private(set) var retainedBytes = 0
            private(set) var occurrences = 0
            private(set) var invalidPhaseSeen = false

            mutating func ingest(_ row: Row) {
                var invalidPhase = false
                if row.line == nil {
                    if let pipeline = row.pipeline { phases[pipeline] = PhaseLogPresentation(now: 0) }
                    else { phases.removeAll() }
                }
                if let pipeline = row.pipeline, let line = row.line {
                    var state = phases[pipeline] ?? PhaseLogPresentation(now: 0)
                    if let update = state.ingest(line, now: 0) {
                        if update == .invalid {
                            state = PhaseLogPresentation(now: 0)
                            invalidPhase = true
                            invalidPhaseSeen = true
                        }
                        phases[pipeline] = state
                        if !invalidPhase { return }
                    }
                }
                guard row.diagnostic || invalidPhase else { return }
                let phase = row.pipeline.flatMap { phases[$0]?.phase?.rawValue }
                let message = invalidPhase ? localized("log.phase.invalid") + "\n" + (row.line ?? row.text)
                    : row.line.map(LogTone.message) ?? row.text
                let severity = invalidPhase ? "warning" : row.line.map {
                    LogTone.classify($0) == .warning ? "warning" : "failure"
                } ?? "unreadable"
                let key = DiagnosticKey(pipeline: row.pipeline, phase: phase, severity: severity, message: message)
                if let index = indices[key] {
                    groups[index].count += 1
                    groups[index].lastSequence = row.sequence
                    retainedBytes += row.text.utf8.count - groups[index].lastOriginal.utf8.count
                    groups[index].lastOriginal = row.text
                } else {
                    indices[key] = groups.count
                    groups.append(DiagnosticGroup(pipeline: row.pipeline, phase: phase, severity: severity,
                        message: message, count: 1, firstSequence: row.sequence, lastSequence: row.sequence,
                        firstOriginal: row.text, lastOriginal: row.text))
                    retainedBytes += message.utf8.count + row.text.utf8.count * 2
                        + (row.pipeline?.utf8.count ?? 0) + (phase?.utf8.count ?? 0)
                }
                occurrences += 1
            }
        }
    }

    struct BatchIssues {
        let groups: [Output.DiagnosticGroup]
        let occurrences: Int
        let fileFailures: [HistoryFileFailure]
        let scannedRows: Int64
        let start: Int64
        let upper: Int64
        let endSource: String
        var ignoredSources: [HistoryIgnoredSource] = []
    }

    final class IssueScanControl {
        private let lock = NSLock()
        private var cancelled = false
        private let deadline = ProcessInfo.processInfo.systemUptime + 15

        func cancel() { lock.lock(); cancelled = true; lock.unlock() }
        var isCancelled: Bool {
            lock.lock()
            defer { lock.unlock() }
            return cancelled
        }
        var shouldInterrupt: Bool { isCancelled || ProcessInfo.processInfo.systemUptime >= deadline }
        func check() throws {
            if isCancelled { throw HostError(message: localized("history.batch_issues.cancelled")) }
            if shouldInterrupt { throw HostError(message: localized("history.batch_issues.limit")) }
        }
    }

    enum OutputDirection { case older, newer }

    struct Candidate {
        let stamp: String
        let url: URL
        let archived: Bool
        let modified: Date
    }
    struct Result {
        let entries: [HistoryEntry]
        let issues: [String]
        let limited: Bool
    }

    static func regularFile(_ url: URL) -> Bool {
        guard let values = try? url.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey]) else { return false }
        return values.isRegularFile == true && values.isSymbolicLink != true
    }

    static func parse(data: Data, stamp: String, audit: URL) -> HistoryAudit {
        var current = HistoryEntry(id: stamp + ":0", stamp: stamp, audit: audit, timestamp: stamp)
        guard data.count <= maximumAuditBytes else {
            current.issues.append(localized("history.issue.too_large"))
            return HistoryAudit(entries: [current], hasEnd: false)
        }
        guard let text = String(data: data, encoding: .utf8) else {
            current.issues.append(localized("history.issue.encoding"))
            return HistoryAudit(entries: [current], hasEnd: false)
        }
        let decoder = JSONDecoder()
        return parse(records: text.split(separator: "\n", omittingEmptySubsequences: true).lazy.map {
            try? decoder.decode(HistoryRecord.self, from: Data($0.utf8))
        }, stamp: stamp, audit: audit)
    }

    private static func parse<S: Sequence>(records: S, stamp: String, audit: URL) -> HistoryAudit
        where S.Element == HistoryRecord? {
        var entries: [HistoryEntry] = []
        var current = HistoryEntry(id: stamp + ":0", stamp: stamp, audit: audit, timestamp: stamp)
        var hasContext = false
        var sawRecord = false
        var runIDs: Set<String> = []
        var invocationIndices: [String: Int] = [:]
        var unplannedRequests = 0
        func request(_ id: String) -> HistoryInvocation? {
            invocationIndices[id].map { current.invocations[$0] }
        }
        let decoder = JSONDecoder()
        func decode<T: Decodable>(_ type: T.Type, from event: String, prefix: String) throws -> T {
            try decoder.decode(type, from: Data(event.dropFirst(prefix.count).utf8))
        }
        func decodeConfig(_ event: String) throws -> HistoryConfigSnapshot {
            let data = Data(event.dropFirst("MFB_HISTORY_CONFIG=".count).utf8)
            guard data.count <= maximumConfigBytes,
                  let object = try JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let values = object["config"] as? [String: Any] else { throw HistoryParseError.invalid }
            let metadata = try decoder.decode(HistoryConfigMetadata.self, from: data)
            func leafPaths(_ object: [String: Any], prefix: String = "") -> Set<String> {
                object.reduce(into: Set<String>()) { paths, field in
                    let path = prefix.isEmpty ? field.key : prefix + "." + field.key
                    if let nested = field.value as? [String: Any] { paths.formUnion(leafPaths(nested, prefix: path)) }
                    else { paths.insert(path) }
                }
            }
            guard metadata.schema_version == 1, ["img", "vid"].contains(metadata.pipeline),
                  !metadata.package_version.isEmpty, !metadata.sources.isEmpty,
                  metadata.sources.values.allSatisfy({ !$0.isEmpty }),
                  Set(metadata.sources.keys) == leafPaths(values),
                  let version = values["config_version"] as? NSNumber,
                  CFGetTypeID(version) != CFBooleanGetTypeID(), version == NSNumber(value: 1)
            else { throw HistoryParseError.invalid }
            let valuesData = try JSONSerialization.data(withJSONObject: values, options: [.prettyPrinted, .sortedKeys])
            let sourcesData = try JSONSerialization.data(withJSONObject: metadata.sources, options: [.prettyPrinted, .sortedKeys])
            guard let valuesJSON = String(data: valuesData, encoding: .utf8),
                  let sourcesJSON = String(data: sourcesData, encoding: .utf8) else { throw HistoryParseError.invalid }
            return HistoryConfigSnapshot(pipeline: metadata.pipeline, packageVersion: metadata.package_version,
                                         values: valuesJSON, sources: sourcesJSON)
        }
        for (index, record) in records.enumerated() {
            guard index < maximumRecordsPerSession else {
                current.historyRecordsIncomplete = true
                current.issues.append(localized("history.issue.entry_limit")); break
            }
            guard let record else {
                current.historyRecordsIncomplete = true
                if current.issues.count < 32 { current.issues.append(localized("history.issue.record", index + 1)) }
                continue
            }
            if !sawRecord { current.timestamp = record.ts; sawRecord = true }
            let event = record.event
            do {
                if event.hasPrefix("MFB_HISTORY_"), !event.hasPrefix("MFB_HISTORY_CONTEXT=") {
                    guard let separator = event.firstIndex(of: "="),
                          let payload = try JSONSerialization.jsonObject(with: Data(event[event.index(after: separator)...].utf8)) as? [String: Any]
                    else { throw HistoryParseError.invalid }
                    let identity = payload["run_id"]
                    if let expected = current.context?.run_id {
                        guard identity as? String == expected else { throw HistoryParseError.invalid }
                    } else if let identity, !(identity is NSNull) {
                        throw HistoryParseError.invalid
                    }
                }
                if event.hasPrefix("MFB_HISTORY_CONTEXT=") {
                    let context = try decode(HistoryContext.self, from: event, prefix: "MFB_HISTORY_CONTEXT=")
                    guard context.schema_version == 1, !context.mode.isEmpty,
                          context.output_sequence.map({ $0 >= 0 }) ?? true,
                          context.run_id.map(validHistoryIdentity) ?? true else { throw HistoryParseError.invalid }
                    if let identity = context.run_id {
                        guard runIDs.insert(identity).inserted else { throw HistoryParseError.invalid }
                    }
                    if hasContext {
                        guard entries.count < maximumEntriesPerSession - 1 else {
                            current.issues.append(localized("history.issue.entry_limit"))
                            break
                        }
                        current.outputUpperSequence = context.output_sequence
                        entries.append(current)
                        invocationIndices.removeAll()
                        unplannedRequests = 0
                        current = HistoryEntry(id: stamp + ":\(entries.count)", stamp: stamp, audit: audit, timestamp: record.ts)
                    }
                    hasContext = true
                    current.legacy = false
                    current.timestamp = record.ts
                    current.context = context
                    current.legacy = false
                } else if event.hasPrefix("MFB_HISTORY_SUMMARY=") {
                    var summary = try decode(HistorySummary.self, from: event, prefix: "MFB_HISTORY_SUMMARY=")
                    for (pipeline, media) in [("img", summary.img), ("vid", summary.vid)] where media.exit_code == -1 {
                        guard media.active, current.hasUniqueSignalledWorker(pipeline) else { throw HistoryParseError.invalid }
                        if pipeline == "img" { summary.img.exit_code = nil } else { summary.vid.exit_code = nil }
                        current.legacySignalSummaryRows[pipeline] = index + 1
                    }
                    guard summary.valid, !current.contradictoryFields.contains("summary") else { throw HistoryParseError.invalid }
                    if current.isRestoreJpeg, summary.size != nil {
                        summary.size = nil
                        summary.sizeInvalid = true
                    }
                    if let previous = current.summary {
                        guard previous.sameOutcomes(as: summary) else {
                            current.summary = nil
                            current.contradictoryFields.insert("summary")
                            throw HistoryParseError.invalid
                        }
                        if previous.size != summary.size || previous.sizeInvalid != summary.sizeInvalid {
                            var merged = previous
                            merged.size = nil
                            merged.sizeInvalid = true
                            current.summary = merged
                        }
                    } else {
                        current.summary = summary
                    }
                    if current.summary?.sizeInvalid == true, current.issues.count < 32,
                       !current.issues.contains(localized("history.space.invalid")) {
                        current.issues.append(localized("history.space.invalid"))
                    }
                } else if event.hasPrefix("MFB_HISTORY_SOURCE_SET=") {
                    let evidence = try decode(HistorySourceSet.self, from: event, prefix: "MFB_HISTORY_SOURCE_SET=")
                    guard let context = current.context, current.finished == nil, evidence.matches(context),
                          current.sourceSet == nil, !current.contradictoryFields.contains("source_set")
                    else { throw HistoryParseError.invalid }
                    current.sourceSet = evidence
                } else if event.hasPrefix(HistoryFilePlan.prefix) {
                    let plan = try decode(HistoryFilePlan.self, from: event, prefix: HistoryFilePlan.prefix)
                    guard let context = current.context, plan.matches(context, inputPlan: current.inputPlan), current.finished == nil,
                          current.invocations.isEmpty, !current.invocationEvidenceInvalid, current.fileQueueStop == nil,
                          !current.contradictoryFields.contains("file_plan"),
                          current.filePlans[plan.invocation_id] == nil,
                          current.fileQueueScope == nil || current.fileQueueScope?.rawValue == plan.schema_version,
                          current.filePlans.isEmpty || plan.queue_total == current.expectedFilePlanCount,
                          current.filePlanSources.insert(Data(plan.source.source.utf8)).inserted else { throw HistoryParseError.invalid }
                    if let index = plan.queue_index, let total = plan.queue_total {
                        guard index == current.filePlans.count, index < total else { throw HistoryParseError.invalid }
                    } else if plan.queue_index != nil || plan.queue_total != nil { throw HistoryParseError.invalid }
                    current.fileQueueScope = HistoryFileQueueScope(rawValue: plan.schema_version)
                    current.expectedFilePlanCount = plan.queue_total
                    current.filePlans[plan.invocation_id] = plan
                } else if event.hasPrefix(HistoryFileQueueStop.prefix) {
                    let stop = try decode(HistoryFileQueueStop.self, from: event, prefix: HistoryFileQueueStop.prefix)
                    guard stop.matches(current) else { throw HistoryParseError.invalid }
                    current.fileQueueStop = stop
                } else if event.hasPrefix("MFB_HISTORY_INPUT_PLAN=") {
                    let plan = try decode(HistoryInputPlan.self, from: event, prefix: "MFB_HISTORY_INPUT_PLAN=")
                    guard let context = current.context, plan.valid(for: context),
                          !current.contradictoryFields.contains("input_plan"),
                          current.inputPlan.map({ $0 == plan }) ?? true
                    else { throw HistoryParseError.invalid }
                    current.inputPlan = plan
                } else if event.hasPrefix("MFB_HISTORY_VERIFICATION=") {
                    let verification = try decode(HistoryVerification.self, from: event, prefix: "MFB_HISTORY_VERIFICATION=")
                    guard verification.valid, !current.contradictoryFields.contains("verification") else { throw HistoryParseError.invalid }
                    if current.isRestoreJpeg {
                        guard let context = current.context, context.inputs.count == 1,
                              let output = context.output, verification.source_path == context.inputs.first,
                              verification.output_path == output else { throw HistoryParseError.invalid }
                    }
                    if let plan = current.inputPlan {
                        guard let source = verification.source_path,
                              let input = plan.inputs.first(where: { $0.source == source }), input.requires_verification,
                              input.output == verification.output_path,
                              current.inputVerifications[source].map({ $0 == verification }) ?? true
                        else { throw HistoryParseError.invalid }
                        current.inputVerifications[source] = verification
                    } else {
                        guard current.context.map({ $0.inputs.count <= 1 }) ?? true,
                              current.verification.map({ $0 == verification }) ?? true
                        else { throw HistoryParseError.invalid }
                        current.verification = verification
                    }
                } else if event.hasPrefix(FastImgRetryReference.historyRequestPrefix) {
                    guard let request = try FastImgRetryReference.decode(event, prefix: FastImgRetryReference.historyRequestPrefix, reused: false),
                          let context = current.context, context.checkpointedMedia, !context.dry_run,
                          context.run_id == request.runId, context.inputs.count == 1, context.matches(strategy: request.strategy),
                          request.matchesInput(context.inputs.first),
                          current.failedRetryRequest == nil, !current.failedRetryInvalid else { throw HistoryParseError.invalid }
                    current.failedRetryRequest = request
                } else if event.hasPrefix(FastImgRetryReference.historyReusedPrefix)
                    || event.hasPrefix(FastImgRetryReference.historyFinalizedPrefix) {
                    let finalized = event.hasPrefix(FastImgRetryReference.historyFinalizedPrefix)
                    let prefix = finalized ? FastImgRetryReference.historyFinalizedPrefix : FastImgRetryReference.historyReusedPrefix
                    guard let reused = try FastImgRetryReference.decode(event, prefix: prefix, reused: !finalized, finalized: finalized),
                          let request = current.failedRetryRequest, request.sameRequest(as: reused),
                          current.failedRetryReused == nil, current.failedRetryFinalized == nil,
                          !current.failedRetryInvalid else { throw HistoryParseError.invalid }
                    if finalized { current.failedRetryFinalized = reused } else { current.failedRetryReused = reused }
                } else if event.hasPrefix(FastImgDeliveryReceipt.historyPrefix) {
                    guard let receipt = try FastImgDeliveryReceipt.decode(event, prefix: FastImgDeliveryReceipt.historyPrefix),
                          let context = current.context, context.checkpointedMedia, !context.dry_run,
                          context.run_id != nil, !current.fastDeliveryInvalid, current.fastDeliveries.count < 64,
                          !current.fastDeliveries.contains(where: { $0.sourceDirectory == receipt.sourceDirectory }) else {
                        throw HistoryParseError.invalid
                    }
                    current.fastDeliveries.append(receipt)
                } else if event.hasPrefix(OutputCleanupReceipt.historyPrefix) {
                    guard let receipt = try OutputCleanupReceipt.decode(event, prefix: OutputCleanupReceipt.historyPrefix),
                          let context = current.context, context.checkpointedMedia, !context.dry_run,
                          let runID = context.run_id, receipt.run_id == runID,
                          !current.outputCleanupInvalid, current.outputCleanups.count < 64 else { throw HistoryParseError.invalid }
                    if let previous = current.outputCleanups.first(where: { Data($0.output_path.utf8) == Data(receipt.output_path.utf8) }) {
                        guard previous == receipt else { throw HistoryParseError.invalid }
                    } else { current.outputCleanups.append(receipt) }
                } else if event.hasPrefix(FastImgCleanupRecoveryResult.historyPrefix) {
                    guard let receipt = try FastImgCleanupRecoveryResult.decode(event, prefix: FastImgCleanupRecoveryResult.historyPrefix),
                          let context = current.context, context.checkpointedMedia, context.shortest_path, !context.dry_run,
                          context.run_id == receipt.run_id, context.inputs.count == 1, current.finished == nil, context.matches(strategy: receipt.strategy),
                          FastImgDeliveryReceipt.samePath(context.inputs.first, receipt.source_path),
                          FastImgDeliveryReceipt.samePath(context.output, receipt.output_path),
                          current.cleanupRecovery == nil, !current.cleanupRecoveryInvalid
                    else { throw HistoryParseError.invalid }
                    current.cleanupRecovery = receipt
                } else if event.hasPrefix(HistoricalOutputCleanup.prefix) {
                    guard event.utf8.count <= 64 * 1024 else { throw HistoryParseError.invalid }
                    let receipt = try decode(HistoricalOutputCleanup.self, from: event, prefix: HistoricalOutputCleanup.prefix)
                    guard receipt.valid, let context = current.context, context.checkpointedMedia, !context.dry_run,
                          context.shortest_path, receipt.run_id == context.run_id, current.finished == nil,
                          !current.historicalOutputCleanupInvalid,
                          current.historicalOutputCleanup.map({ $0 == receipt }) ?? true else { throw HistoryParseError.invalid }
                    current.historicalOutputCleanup = receipt
                } else if event.hasPrefix("MFB_HISTORY_CONFIG=") {
                    current.configMarkerSeen = true
                    let snapshot = try decodeConfig(event)
                    let metadata = try decode(HistoryConfigMetadata.self, from: event, prefix: "MFB_HISTORY_CONFIG=")
                    if let id = metadata.invocation_id {
                        guard let invocation = request(id),
                              invocation.pipeline == snapshot.pipeline, current.invocationConfigs[id] == nil,
                              !current.invocationEvidenceInvalid else { throw HistoryParseError.invalid }
                        current.invocationConfigs[id] = snapshot
                    } else {
                        let object = try JSONSerialization.jsonObject(with: Data(event.dropFirst("MFB_HISTORY_CONFIG=".count).utf8)) as? [String: Any]
                        guard object?["invocation_id"] == nil, current.invocations.isEmpty else { throw HistoryParseError.invalid }
                    }
                    current.configInvocationCount += 1
                    if !current.configSet.contains(snapshot) {
                        guard current.configSnapshots.count < maximumConfigSnapshots else { throw HistoryParseError.invalid }
                        current.configSet.insert(snapshot)
                        current.configSnapshots.append(snapshot)
                    }
                } else if event.hasPrefix("MFB_HISTORY_INVOCATION=") {
                    let invocation = try decode(HistoryInvocation.self, from: event, prefix: "MFB_HISTORY_INVOCATION=")
                    guard current.context != nil, current.finished == nil, invocation.valid,
                          !current.invocationEvidenceInvalid, invocationIndices[invocation.invocation_id] == nil
                    else { throw HistoryParseError.invalid }
                    if let plan = current.filePlans[invocation.invocation_id] {
                        guard current.fileQueueStop == nil, !current.contradictoryFields.contains("file_plan"),
                              plan.matches(invocation) else { throw HistoryParseError.invalid }
                    } else {
                        let covered = current.fileQueueScope?.covers(invocation.pipeline) ?? (invocation.pipeline == "img")
                        let requiresPlan = covered && invocation.arguments.first == "run"
                            && (!current.filePlans.isEmpty || current.contradictoryFields.contains("file_plan"))
                        guard invocation.plan_arguments_sha256 == nil, !requiresPlan, unplannedRequests < 1_000
                        else { throw HistoryParseError.invalid }
                        unplannedRequests += 1
                    }
                    invocationIndices[invocation.invocation_id] = current.invocations.count
                    current.invocations.append(invocation)
                } else if event.hasPrefix(HistoryFileAdmission.prefix) {
                    let data = Data(event.dropFirst(HistoryFileAdmission.prefix.count).utf8)
                    guard data.count <= 4096, let payload = try JSONSerialization.jsonObject(with: data) as? [String: Any],
                          Set(payload.keys) == ["schema_version", "run_id", "invocation_id", "pipeline", "state", "reason_code"]
                    else { throw HistoryParseError.invalid }
                    let admission = try decoder.decode(HistoryFileAdmission.self, from: data)
                    guard current.finished == nil, current.fileQueueStop == nil, !current.contradictoryFields.contains("file_admission"),
                          !current.workerExecutionEvidenceInvalid, !current.invocationEvidenceInvalid,
                          admission.schema_version == 1, admission.state == "rejected_before_spawn", ["source_admission_changed", "source_leaf_symlink"].contains(admission.reason_code),
                          let plan = current.filePlans[admission.invocation_id], plan.schema_version >= 3,
                          let invocation = request(admission.invocation_id), plan.matches(invocation),
                          admission.run_id == invocation.run_id, admission.pipeline == invocation.pipeline,
                          current.workerExecutions[admission.invocation_id] == nil,
                          current.rejectedBeforeSpawn.insert(admission.invocation_id).inserted else { throw HistoryParseError.invalid }
                } else if event.hasPrefix("MFB_HISTORY_WORKER_EXECUTION=") {
                    let observation = try decode(HistoryWorkerExecution.self, from: event, prefix: "MFB_HISTORY_WORKER_EXECUTION=")
                    guard current.finished == nil, !current.workerExecutionEvidenceInvalid, !current.invocationEvidenceInvalid,
                          observation.valid, !current.rejectedBeforeSpawn.contains(observation.invocation_id),
                          let invocation = request(observation.invocation_id),
                          observation.pipeline == invocation.pipeline, observation.run_id == invocation.run_id else {
                        throw HistoryParseError.invalid
                    }
                    let previous = current.workerExecutions[observation.invocation_id] ?? []
                    if observation.state == "spawned" {
                        guard previous.isEmpty else { throw HistoryParseError.invalid }
                    } else {
                        guard previous.count == 1, previous[0].state == "spawned", previous[0].pid == observation.pid else {
                            throw HistoryParseError.invalid
                        }
                    }
                    current.workerExecutions[observation.invocation_id] = previous + [observation]
                } else if event.hasPrefix(HistoryOutputStorage.prefix) {
                    let data = Data(event.dropFirst(HistoryOutputStorage.prefix.count).utf8)
                    guard data.count <= 32 * 1024,
                          let object = try JSONSerialization.jsonObject(with: data) as? [String: Any],
                          Set(object.keys).isSubset(of: ["schema_version", "scope", "run_id", "invocation_id", "pipeline", "state",
                                                       "observed_records", "committed_records", "committed_utf8_bytes", "capture_complete", "diagnostic"]),
                          ["run_id", "observed_records", "diagnostic"].allSatisfy({ object[$0] != nil })
                    else { throw HistoryParseError.invalid }
                    let receipt = try decoder.decode(HistoryOutputStorage.self, from: data)
                    guard receipt.valid,
                          let invocation = request(receipt.invocation_id),
                          receipt.run_id == invocation.run_id, receipt.pipeline == invocation.pipeline,
                          !current.invalidOutputStorageInvocations.contains(receipt.invocation_id),
                          current.outputStorage[receipt.invocation_id].map({ $0 == receipt }) ?? true
                    else { throw HistoryParseError.invalid }
                    current.outputStorage[receipt.invocation_id] = receipt
                } else if event.hasPrefix("MFB_HISTORY_FINISHED=") {
                    let finished = try decode(HistoryFinished.self, from: event, prefix: "MFB_HISTORY_FINISHED=")
                    guard finished.schema_version == 1, ["completed", "failed", "cancelled"].contains(finished.outcome),
                          finished.completed_with_file_errors != true || (finished.outcome == "failed" && finished.error?.isEmpty == false),
                          finished.photos_quarantine_blocked.map({
                              $0 > 0 && finished.outcome == "failed" && finished.error?.isEmpty == false
                                  && finished.completed_with_file_errors != true
                          }) ?? true,
                          finished.verification_unavailable == nil || (finished.outcome == "failed"
                              && finished.error?.isEmpty == false && finished.completed_with_file_errors != true
                              && finished.photos_quarantine_blocked == nil && current.context?.checkpointedMedia == true
                              && current.context?.dry_run == false && current.context?.run_id != nil),
                          current.context?.output_sequence == nil || finished.output_sequence != nil,
                          finished.output_sequence.map({ $0 >= (current.context?.output_sequence ?? 0) }) ?? true,
                          !current.contradictoryFields.contains("finished")
                    else { throw HistoryParseError.invalid }
                    if let previous = current.finished, previous != finished {
                        current.finished = nil
                        current.contradictoryFields.insert("finished")
                        throw HistoryParseError.invalid
                    }
                    current.finished = finished
                } else if event.hasPrefix("SESSION_COMPLETED") {
                    if !hasContext {
                        current.legacy = true
                        current.legacyEnded = true
                        current.summary = legacySummary(event)
                    }
                } else if event == "SESSION_STARTED", !hasContext {
                    current.legacy = true
                } else if event.hasPrefix("MFB_HISTORY_") {
                    throw HistoryParseError.invalid
                }
            } catch {
                if event.hasPrefix(FastImgRetryReference.historyRequestPrefix) || event.hasPrefix(FastImgRetryReference.historyReusedPrefix)
                    || event.hasPrefix(FastImgRetryReference.historyFinalizedPrefix) {
                    current.failedRetryInvalid = true
                    current.failedRetryReused = nil
                    current.failedRetryFinalized = nil
                }
                if event.hasPrefix(FastImgDeliveryReceipt.historyPrefix) {
                    current.fastDeliveries.removeAll()
                    current.fastDeliveryInvalid = true
                }
                if event.hasPrefix(HistoryOutputStorage.prefix) {
                    let object = try? JSONSerialization.jsonObject(with: Data(event.dropFirst(HistoryOutputStorage.prefix.count).utf8)) as? [String: Any]
                    if let identity = object?["invocation_id"] as? String,
                       invocationIndices[identity] != nil {
                        current.invalidOutputStorageInvocations.insert(identity)
                    } else { current.unboundOutputStorageInvalid = true }
                    continue
                }
                if event.hasPrefix(OutputCleanupReceipt.historyPrefix) {
                    current.outputCleanups.removeAll()
                    current.outputCleanupInvalid = true
                }
                if event.hasPrefix(FastImgCleanupRecoveryResult.historyPrefix) {
                    current.cleanupRecovery = nil
                    current.cleanupRecoveryInvalid = true
                }
                if event.hasPrefix(HistoricalOutputCleanup.prefix) {
                    current.historicalOutputCleanup = nil
                    current.historicalOutputCleanupInvalid = true
                    continue
                }
                if event.hasPrefix(HistoryFilePlan.prefix) {
                    current.filePlans.removeAll()
                    current.filePlanSources.removeAll()
                    current.contradictoryFields.insert("file_plan")
                }
                if event.hasPrefix(HistoryFileAdmission.prefix) {
                    current.contradictoryFields.insert("file_admission")
                }
                if event.hasPrefix(HistoryFileQueueStop.prefix) {
                    current.fileQueueStop = nil
                    current.contradictoryFields.insert("file_queue_stop")
                }
                if event.hasPrefix("MFB_HISTORY_CONFIG=") { current.configEvidenceInvalid = true }
                if event.hasPrefix("MFB_HISTORY_INVOCATION=") {
                    invocationIndices.removeAll()
                    current.invocations.removeAll()
                    current.invocationConfigs.removeAll()
                    current.invocationEvidenceInvalid = true
                    current.contradictoryFields.insert("invocation")
                }
                if event.hasPrefix("MFB_HISTORY_WORKER_EXECUTION=") || event.hasPrefix("MFB_HISTORY_INVOCATION=") {
                    current.workerExecutions.removeAll()
                    current.workerExecutionEvidenceInvalid = true
                    current.contradictoryFields.insert("worker_execution")
                }
                if event.hasPrefix("MFB_HISTORY_SUMMARY=") {
                    current.summary = nil
                    current.contradictoryFields.insert("summary")
                } else if event.hasPrefix("MFB_HISTORY_VERIFICATION=") {
                    current.verification = nil
                    current.contradictoryFields.insert("verification")
                } else if event.hasPrefix("MFB_HISTORY_SOURCE_SET=") {
                    current.sourceSet = nil
                    current.contradictoryFields.insert("source_set")
                } else if event.hasPrefix("MFB_HISTORY_INPUT_PLAN=") {
                    current.inputPlan = nil
                    current.verification = nil
                    current.contradictoryFields.insert("input_plan")
                } else if event.hasPrefix("MFB_HISTORY_FINISHED=") {
                    current.finished = nil
                    current.contradictoryFields.insert("finished")
                }
                if current.issues.count < 32 { current.issues.append(localized("history.issue.payload", index + 1)) }
            }
        }
        if !sawRecord { current.issues.append(localized("history.issue.empty")) }
        entries.append(current)
        for index in entries.indices {
            // Later requests or a contradictory terminal outcome can invalidate a previously unique observation.
            let legacy = entries[index].legacySignalSummaryRows
            if let row = legacy.values.min(), !(entries[index].finished.map { ["cancelled", "failed"].contains($0.outcome) } == true
                && legacy.keys.allSatisfy(entries[index].hasUniqueSignalledWorker)) {
                entries[index].summary = nil
                entries[index].contradictoryFields.insert("summary")
                if entries[index].issues.count < 32 { entries[index].issues.append(localized("history.issue.payload", row)) }
            }
            entries[index].aggregateInputVerification()
            let entry = entries[index]
            if entry.fastDeliveries.contains(where: { receipt in
                guard let source = receipt.sourceDirectory, let output = receipt.outputDirectory else { return true }
                if let plan = entry.inputPlan {
                    return !plan.inputs.contains(where: { FastImgDeliveryReceipt.samePath($0.source, source)
                        && FastImgDeliveryReceipt.samePath($0.output, output) })
                }
                return entry.context?.inputs.count != 1
                    || !(FastImgDeliveryReceipt.samePath(entry.context?.inputs.first, source)
                        || receipt.matchesEmptySelection(entry.context?.inputs.first)
                        || entry.verifiedSingleFileDelivery(receipt))
                    || entry.context?.output.map({ !FastImgDeliveryReceipt.samePath($0, output) }) == true
            }) {
                entries[index].fastDeliveries.removeAll()
                entries[index].fastDeliveryInvalid = true
                entries[index].issues.append(localized("result.delivery_invalid"))
            }
            let planOutputs = entries[index].inputPlan?.inputs.compactMap(\.output)
            let contextOutput = entries[index].context?.output
            let verifiedOutput = entries[index].verification?.output_path
            let outputs = planOutputs ?? [verifiedOutput ?? contextOutput].compactMap { $0 }
            let noCleanupOutputs = entries[index].fastDeliveries
                .filter { $0.isRetainedOnly || $0.hasEmptyDiscovery }.compactMap(\.outputDirectory)
            let interruptedOutput = entries[index].interruptedStorageDelivery?.outputDirectory
            let conflictingOutputs: Bool
            if planOutputs == nil, let contextOutput, let verifiedOutput {
                conflictingOutputs = Data(contextOutput.utf8) != Data(verifiedOutput.utf8)
            } else { conflictingOutputs = false }
            if entries[index].outputCleanups.contains(where: { receipt in
                if conflictingOutputs { return true }
                if receipt.outcome == "verification_blocked", outputs.isEmpty,
                   FastImgDeliveryReceipt.samePath(receipt.output_path, interruptedOutput) { return false }
                if receipt.outcome == "not_requested",
                   noCleanupOutputs.contains(where: { FastImgDeliveryReceipt.samePath($0, receipt.output_path) }) {
                    return false
                }
                return entry.context?.shortest_path != (receipt.outcome != "not_requested")
                    || !outputs.contains(where: { FastImgDeliveryReceipt.samePath($0, receipt.output_path) })
            }) {
                entries[index].outputCleanups.removeAll()
                entries[index].outputCleanupInvalid = true
                entries[index].issues.append(localized("cleanup.invalid"))
            }
            if entry.cleanupRecovery != nil, entries[index].recoveryCleanupReceipt == nil {
                entries[index].cleanupRecoveryInvalid = true
                entries[index].issues.append(localized("cleanup.recovery.unconfirmed"))
            }
            if let historical = entry.historicalOutputCleanup,
               entries[index].outputCleanupInvalid || !entries[index].outputCleanups.contains(where: {
                   ["removed", "already_absent", "residual"].contains($0.outcome)
                       && FastImgDeliveryReceipt.samePath($0.output_path, historical.current_output)
               }) {
                entries[index].historicalOutputCleanup = nil
                entries[index].historicalOutputCleanupInvalid = true
            }
        }
        let hasEnd = entries.allSatisfy {
            $0.issues.isEmpty && ($0.context != nil && $0.finished != nil || $0.legacy && $0.legacyEnded)
        }
        return HistoryAudit(entries: entries, hasEnd: hasEnd)
    }

    private static func legacySummary(_ event: String) -> HistorySummary? {
        func value(_ keys: [String]) -> Int? {
            for key in keys {
                let pattern = "(?:^|\\s)" + NSRegularExpression.escapedPattern(for: key) + "=([^\\s]+)"
                guard let expression = try? NSRegularExpression(pattern: pattern),
                      let match = expression.firstMatch(in: event, range: NSRange(event.startIndex..., in: event)),
                      let range = Range(match.range(at: 1), in: event) else { continue }
                return Int(event[range]).flatMap { $0 >= 0 ? $0 : nil }
            }
            return nil
        }
        func media(_ names: [String]) -> HistoryMedia {
            func count(_ suffix: String) -> Int? { value(names.map { $0 + "_" + suffix }) }
            return HistoryMedia(active: true, succeeded: count("ok"), skipped: count("skip"),
                                ignored: count("ignore"), failed: count("fail"), unprocessed: count("unprocessed"), exit_code: nil)
        }
        let summary = HistorySummary(schema_version: 1, count_scope: "processor_outcomes", img: media(["images", "image"]),
                                     vid: media(["videos", "video"]),
                                     integrity: .init(state: nil, issue_count: value(["integrity_issues"])),
                                     failed_files: [], skipped_files: [])
        return summary.valid ? summary : nil
    }

    private static func databaseError(_ database: OpaquePointer?, _ detail: String? = nil) -> HostError {
        HostError(message: localized("history.issue.read") + " (history.sqlite3: "
                  + (detail ?? String(cString: sqlite3_errmsg(database))) + ")")
    }

    private static func statement(_ database: OpaquePointer, _ sql: String) throws -> OpaquePointer {
        var value: OpaquePointer?
        guard sqlite3_prepare_v2(database, sql, -1, &value, nil) == SQLITE_OK, let value else {
            if let value { sqlite3_finalize(value) }
            throw databaseError(database)
        }
        return value
    }

    private static func databaseText(_ statement: OpaquePointer, _ column: Int32, database: OpaquePointer) throws -> String {
        guard sqlite3_column_type(statement, column) == SQLITE_TEXT,
              let bytes = sqlite3_column_text(statement, column),
              let text = String(data: Data(bytes: bytes, count: Int(sqlite3_column_bytes(statement, column))), encoding: .utf8)
        else { throw databaseError(database, "invalid text record") }
        return text
    }

    fileprivate static func databasePath(_ url: URL) throws -> String {
        // Foundation preserves the /var alias; SQLite NOFOLLOW needs the real parent.
        let parent = url.deletingLastPathComponent().withUnsafeFileSystemRepresentation { path -> String? in
            guard let path, let resolved = realpath(path, nil) else { return nil }
            defer { free(resolved) }
            return String(cString: resolved)
        }
        guard let parent else { throw databaseError(nil, "resolve database parent directory") }
        return parent + "/" + url.lastPathComponent
    }

    static func needsReadOnlyPreparation(directory: URL) throws -> Bool {
        let url = directory.appendingPathComponent("history.sqlite3")
        guard regularFile(url) else { return false }
        var database: OpaquePointer?
        defer { if let database { sqlite3_close(database) } }
        let opened = sqlite3_open_v2(try databasePath(url), &database, SQLITE_OPEN_READONLY | SQLITE_OPEN_NOFOLLOW, nil)
        if opened & 0xff == SQLITE_CANTOPEN { return true }
        guard opened == SQLITE_OK, let database else { return false }
        return sqlite3_exec(database, "PRAGMA user_version", nil, nil, nil) & 0xff == SQLITE_CANTOPEN
    }

    static func loadForDisplay(directory: URL, prepare: () throws -> Void) throws -> Result {
        if try needsReadOnlyPreparation(directory: directory) { try prepare() }
        return try load(directory: directory)
    }

    static func output(for entry: HistoryEntry, cursor: Int64? = nil,
                       direction: OutputDirection = .older, upperSnapshot: Int64? = nil) throws -> Output {
        guard entry.hasStoredOutput, let start = entry.context?.output_sequence, start >= 0,
              regularFile(entry.audit) else { throw databaseError(nil, "processing output is unavailable") }
        var end = entry.finished?.output_sequence ?? entry.outputUpperSequence ?? Int64.max
        guard end >= start else { throw databaseError(nil, "invalid processing output range") }
        let path = try databasePath(entry.audit)
        var handle: OpaquePointer?
        guard sqlite3_open_v2(path, &handle, SQLITE_OPEN_READONLY | SQLITE_OPEN_NOFOLLOW, nil) == SQLITE_OK,
              let database = handle else {
            let error = databaseError(handle, "open \(path): \(String(cString: sqlite3_errmsg(handle))) (\(sqlite3_extended_errcode(handle)))")
            if let handle { sqlite3_close(handle) }
            throw error
        }
        defer { sqlite3_close(database) }
        sqlite3_limit(database, SQLITE_LIMIT_LENGTH, Int32(maximumAuditBytes))
        guard sqlite3_busy_timeout(database, 1_000) == SQLITE_OK,
              sqlite3_exec(database, "PRAGMA query_only=ON; BEGIN", nil, nil, nil) == SQLITE_OK else { throw databaseError(database) }
        let version = try statement(database, "PRAGMA user_version")
        defer { sqlite3_finalize(version) }
        guard sqlite3_step(version) == SQLITE_ROW, (2...3).contains(sqlite3_column_int(version, 0)) else {
            throw databaseError(database, "unsupported output schema")
        }
        if let upperSnapshot { end = min(end, upperSnapshot) }
        else {
            let maximum = try statement(database, "SELECT COALESCE(MAX(sequence), 0) FROM history_output WHERE session_id=?")
            defer { sqlite3_finalize(maximum) }
            guard entry.stamp.withCString({ sqlite3_bind_text(maximum, 1, $0, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self)) }) == SQLITE_OK,
                  sqlite3_step(maximum) == SQLITE_ROW else { throw databaseError(database) }
            end = min(end, max(start, sqlite3_column_int64(maximum, 0)))
        }
        func bind(_ query: OpaquePointer) throws {
            guard entry.stamp.withCString({ sqlite3_bind_text(query, 1, $0, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self)) }) == SQLITE_OK,
                  sqlite3_bind_int64(query, 2, start) == SQLITE_OK, sqlite3_bind_int64(query, 3, end) == SQLITE_OK else {
                throw databaseError(database)
            }
        }
        let count = try statement(database, "SELECT COUNT(*) FROM history_output WHERE session_id=? AND sequence>? AND sequence<=?")
        defer { sqlite3_finalize(count) }
        try bind(count)
        guard sqlite3_step(count) == SQLITE_ROW, sqlite3_column_type(count, 0) == SQLITE_INTEGER,
              sqlite3_column_int64(count, 0) >= 0 else { throw databaseError(database, "invalid output count") }
        let total = sqlite3_column_int64(count, 0)
        let ascending = direction == .newer
        // Inspect lengths before fetching payloads so an oversized row can become an explicit, navigable placeholder.
        let columns = ["ts", "pipeline", "line"].map {
            "CASE WHEN typeof(\($0))='text' AND length(CAST(\($0) AS BLOB))<=\(maximumOutputBytes) THEN \($0) ELSE NULL END"
        }.joined(separator: ", ")
        let cursorClause = cursor == nil ? "" : " AND sequence\(ascending ? ">" : "<")?"
        let query = try statement(database, "SELECT sequence, \(columns) FROM history_output WHERE session_id=? AND sequence>? AND sequence<=?\(cursorClause) ORDER BY sequence \(ascending ? "ASC" : "DESC") LIMIT \(maximumOutputLines)")
        defer { sqlite3_finalize(query) }
        try bind(query)
        if let cursor, sqlite3_bind_int64(query, 4, cursor) != SQLITE_OK { throw databaseError(database) }
        var rows: [Output.Row] = []
        var issues: [String] = []
        var bytes = 0
        while true {
            let result = sqlite3_step(query)
            if result == SQLITE_DONE { break }
            guard result == SQLITE_ROW else { throw databaseError(database) }
            let sequence = sqlite3_column_int64(query, 0)
            var text: String
            var diagnostic = false
            var pipeline: String?
            var line: String?
            do {
                let ts = try databaseText(query, 1, database: database)
                let rawPipeline = try databaseText(query, 2, database: database)
                pipeline = rawPipeline
                let rawLine = try databaseText(query, 3, database: database)
                text = "[\(ts)] \(rawPipeline): \(rawLine)"
                let tone = LogTone.classify(rawLine)
                diagnostic = tone == .warning || tone == .failure
                if text.utf8.count + 1 > maximumOutputBytes { throw HistoryParseError.invalid }
                line = rawLine
            } catch {
                text = localized("history.output.row_issue", sequence)
                issues.append(text)
                diagnostic = true
            }
            let size = text.utf8.count + 1
            guard size <= maximumOutputBytes - bytes else { break }
            bytes += size
            rows.append(Output.Row(sequence: sequence, text: text, diagnostic: diagnostic, pipeline: pipeline, line: line))
        }
        if !ascending { rows.reverse() }
        var ordinal: Int64 = 0
        if let first = rows.first {
            let rank = try statement(database, "SELECT COUNT(*) FROM history_output WHERE session_id=? AND sequence>? AND sequence<=?")
            defer { sqlite3_finalize(rank) }
            try bind(rank)
            guard sqlite3_bind_int64(rank, 3, first.sequence) == SQLITE_OK, sqlite3_step(rank) == SQLITE_ROW else { throw databaseError(database) }
            ordinal = sqlite3_column_int64(rank, 0)
        }
        guard sqlite3_exec(database, "COMMIT", nil, nil, nil) == SQLITE_OK else { throw databaseError(database) }
        return Output(rows: rows, total: total, upper: end, firstOrdinal: ordinal, issues: issues)
    }

    static func batchIssues(for selected: HistoryEntry, control: IssueScanControl = IssueScanControl(), ignoredOnly: Bool = false) throws -> BatchIssues {
        try control.check()
        guard selected.hasStoredOutput, let selectedContext = selected.context,
              let start = selectedContext.output_sequence, start >= 0, regularFile(selected.audit) else {
            throw HostError(message: localized("history.batch_issues.invalid"))
        }
        let path = try databasePath(selected.audit)
        var handle: OpaquePointer?
        guard sqlite3_open_v2(path, &handle, SQLITE_OPEN_READONLY | SQLITE_OPEN_NOFOLLOW, nil) == SQLITE_OK,
              let database = handle else {
            let error = databaseError(handle)
            if let handle { sqlite3_close(handle) }
            throw error
        }
        defer { sqlite3_close(database) }
        sqlite3_limit(database, SQLITE_LIMIT_LENGTH, Int32(maximumAuditBytes))
        sqlite3_progress_handler(database, 1_000, { pointer in
            guard let pointer else { return 1 }
            return Unmanaged<IssueScanControl>.fromOpaque(pointer).takeUnretainedValue().shouldInterrupt ? 1 : 0
        }, Unmanaged.passUnretained(control).toOpaque())
        defer { sqlite3_progress_handler(database, 0, nil, nil) }
        guard sqlite3_busy_timeout(database, 1_000) == SQLITE_OK,
              sqlite3_exec(database, "PRAGMA query_only=ON; BEGIN", nil, nil, nil) == SQLITE_OK else {
            try control.check()
            throw databaseError(database)
        }
        let version = try statement(database, "PRAGMA user_version")
        defer { sqlite3_finalize(version) }
        guard sqlite3_step(version) == SQLITE_ROW, (2...3).contains(sqlite3_column_int(version, 0)) else {
            try control.check()
            throw databaseError(database, "unsupported output schema")
        }
        var bytes = 0
        var limited = false
        let audit = try databaseAudit(database, stamp: selected.stamp, url: selected.audit, readBytes: &bytes, limited: &limited)
        try control.check()
        guard !limited else { throw HostError(message: localized("history.batch_issues.limit")) }
        guard let entry = audit.entries.first(where: { $0.id == selected.id && $0.context == selectedContext }),
              entry.issues.isEmpty, entry.contradictoryFields.isEmpty, !entry.legacy else {
            throw HostError(message: localized("history.batch_issues.invalid"))
        }
        let maximum = try statement(database, "SELECT COALESCE(MAX(sequence), 0) FROM history_output WHERE session_id=?")
        defer { sqlite3_finalize(maximum) }
        guard selected.stamp.withCString({ sqlite3_bind_text(maximum, 1, $0, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self)) }) == SQLITE_OK,
              sqlite3_step(maximum) == SQLITE_ROW, sqlite3_column_type(maximum, 0) == SQLITE_INTEGER else {
            try control.check()
            throw databaseError(database)
        }
        let snapshotEnd = sqlite3_column_int64(maximum, 0)
        let knownEnd = entry.finished?.output_sequence ?? entry.outputUpperSequence
        let end = knownEnd ?? max(start, snapshotEnd)
        guard end >= start, knownEnd.map({ $0 == start || snapshotEnd >= $0 }) ?? true,
              entry.outputUpperSequence.map({ $0 >= start && end <= $0 }) ?? true else {
            throw HostError(message: localized("history.batch_issues.invalid"))
        }
        func bind(_ query: OpaquePointer) throws {
            guard selected.stamp.withCString({ sqlite3_bind_text(query, 1, $0, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self)) }) == SQLITE_OK,
                  sqlite3_bind_int64(query, 2, start) == SQLITE_OK, sqlite3_bind_int64(query, 3, end) == SQLITE_OK else {
                throw databaseError(database)
            }
            if ignoredOnly {
                guard HistoryIgnoredSource.prefix.withCString({ sqlite3_bind_text(query, 4, $0, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self)) }) == SQLITE_OK else {
                    throw databaseError(database)
                }
            }
        }
        let markerFilter = ignoredOnly ? " AND substr(CAST(line AS BLOB),1,\(HistoryIgnoredSource.prefix.utf8.count))=CAST(?4 AS BLOB)" : ""
        let count = try statement(database, "SELECT COUNT(*) FROM history_output WHERE session_id=? AND sequence>? AND sequence<=?" + markerFilter)
        defer { sqlite3_finalize(count) }
        try bind(count)
        guard sqlite3_step(count) == SQLITE_ROW, sqlite3_column_type(count, 0) == SQLITE_INTEGER else {
            try control.check()
            throw databaseError(database)
        }
        let total = sqlite3_column_int64(count, 0)
        guard total >= 0, total <= Int64(maximumRecordsPerSession) else { throw HostError(message: localized("history.batch_issues.limit")) }
        let columns = ["ts", "pipeline", "line"].map {
            "CASE WHEN typeof(\($0))='text' AND length(CAST(\($0) AS BLOB))<=\(maximumOutputBytes) THEN \($0) ELSE NULL END"
        }.joined(separator: ", ")
        let query = try statement(database, "SELECT sequence, \(columns) FROM history_output WHERE session_id=? AND sequence>? AND sequence<=?" + markerFilter + " ORDER BY sequence")
        defer { sqlite3_finalize(query) }
        try bind(query)
        var accumulator = Output.DiagnosticAccumulator()
        var fileFailures: [HistoryFileFailure] = []
        var ignoredSources: [HistoryIgnoredSource] = []
        var failureBytes = 0
        var scanned: Int64 = 0
        var previous = start
        while true {
            try control.check()
            let result = sqlite3_step(query)
            if result == SQLITE_DONE { break }
            guard result == SQLITE_ROW else { try control.check(); throw databaseError(database) }
            let sequence = sqlite3_column_int64(query, 0)
            guard sqlite3_column_type(query, 0) == SQLITE_INTEGER, sequence > previous, sequence <= end else {
                throw HostError(message: localized("history.batch_issues.invalid"))
            }
            let length = (1...3).reduce(0) { $0 + Int(sqlite3_column_bytes(query, Int32($1))) }
            guard length <= maximumOutputBytes, length <= maximumScanBytes - bytes else {
                throw HostError(message: localized("history.batch_issues.limit"))
            }
            let timestamp = try databaseText(query, 1, database: database)
            let pipeline = try databaseText(query, 2, database: database)
            let line = try databaseText(query, 3, database: database)
            guard !timestamp.isEmpty, !pipeline.isEmpty else { throw HostError(message: localized("history.batch_issues.invalid")) }
            do {
                if let ignored = try HistoryIgnoredSource.decode(line) {
                    guard ignored.run_id == selectedContext.run_id, ignored.pipeline == pipeline.lowercased(),
                          entry.invocations.contains(where: { $0.invocation_id == ignored.invocation_id && $0.run_id == ignored.run_id && $0.pipeline == ignored.pipeline }) else {
                        throw HistoryIgnoredSource.invalid()
                    }
                    if ignoredOnly {
                        guard ignoredSources.count < 4_096, length <= maximumOutputBytes - failureBytes else {
                            throw HostError(message: localized("history.batch_issues.limit"))
                        }
                        ignoredSources.append(ignored)
                        failureBytes += length
                    }
                } else if !ignoredOnly, var failure = try HistoryFileFailure.parse(line, context: selectedContext, invocations: entry.invocations, pipeline: pipeline) {
                    guard fileFailures.count < 4_096, length <= maximumOutputBytes - failureBytes else {
                        throw HostError(message: localized("history.batch_issues.limit"))
                    }
                    failure.outputSequence = sequence
                    fileFailures.append(failure)
                    failureBytes += length
                }
            } catch let error as HostError { throw error }
            catch { throw HostError(message: localized("history.batch_issues.invalid")) }
            if !ignoredOnly && !line.hasPrefix(HistoryIgnoredSource.prefix) {
                let tone = LogTone.classify(line)
                accumulator.ingest(Output.Row(sequence: sequence, text: "[\(timestamp)] \(pipeline): \(line)",
                    diagnostic: tone == .warning || tone == .failure, pipeline: pipeline, line: line))
            }
            guard !accumulator.invalidPhaseSeen else { throw HostError(message: localized("history.batch_issues.invalid")) }
            guard accumulator.groups.count <= 4_096, accumulator.retainedBytes <= maximumOutputBytes - failureBytes else {
                throw HostError(message: localized("history.batch_issues.limit"))
            }
            bytes += length
            scanned += 1
            previous = sequence
        }
        try control.check()
        guard scanned == total else { throw HostError(message: localized("history.batch_issues.invalid")) }
        if ignoredOnly { ignoredSources = try HistoryIgnoredSource.reconcile(ignoredSources, expected: entry.ignoredByImageWorker) }
        guard sqlite3_exec(database, "COMMIT", nil, nil, nil) == SQLITE_OK else {
            try control.check()
            throw databaseError(database)
        }
        return BatchIssues(groups: accumulator.groups, occurrences: accumulator.occurrences,
            fileFailures: fileFailures, scannedRows: scanned, start: start, upper: end, endSource: entry.outputEndSource,
            ignoredSources: ignoredSources)
    }

    static func diagnosticArtifact(for selected: HistoryEntry) throws -> Data {
        guard selected.hasStoredOutput, let selectedContext = selected.context,
              let start = selectedContext.output_sequence, regularFile(selected.audit) else {
            throw HostError(message: localized("history.export.invalid"))
        }
        let path = try databasePath(selected.audit)
        var handle: OpaquePointer?
        guard sqlite3_open_v2(path, &handle, SQLITE_OPEN_READONLY | SQLITE_OPEN_NOFOLLOW, nil) == SQLITE_OK,
              let database = handle else {
            let error = databaseError(handle)
            if let handle { sqlite3_close(handle) }
            throw error
        }
        defer { sqlite3_close(database) }
        sqlite3_limit(database, SQLITE_LIMIT_LENGTH, Int32(maximumAuditBytes))
        guard sqlite3_busy_timeout(database, 1_000) == SQLITE_OK,
              sqlite3_exec(database, "PRAGMA query_only=ON; BEGIN", nil, nil, nil) == SQLITE_OK else { throw databaseError(database) }
        let version = try statement(database, "PRAGMA user_version")
        defer { sqlite3_finalize(version) }
        guard sqlite3_step(version) == SQLITE_ROW, (2...3).contains(sqlite3_column_int(version, 0)) else { throw databaseError(database, "unsupported output schema") }
        var bytes = 0
        var limited = false
        let audit = try databaseAudit(database, stamp: selected.stamp, url: selected.audit, readBytes: &bytes, limited: &limited)
        guard !limited else { throw HostError(message: localized("history.export.limit")) }
        guard let entry = audit.entries.first(where: { $0.id == selected.id && $0.context == selectedContext }),
               entry.issues.isEmpty || entry.exportableSignalSizeIssue,
               entry.contradictoryFields.isEmpty, !entry.configEvidenceInvalid, !entry.invocationEvidenceInvalid,
              !entry.legacy, let context = entry.context else { throw HostError(message: localized("history.export.invalid")) }
        let maximum = try statement(database, "SELECT COALESCE(MAX(sequence), 0) FROM history_output WHERE session_id=?")
        defer { sqlite3_finalize(maximum) }
        guard selected.stamp.withCString({ sqlite3_bind_text(maximum, 1, $0, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self)) }) == SQLITE_OK,
              sqlite3_step(maximum) == SQLITE_ROW, sqlite3_column_type(maximum, 0) == SQLITE_INTEGER else { throw databaseError(database) }
        let snapshotEnd = sqlite3_column_int64(maximum, 0)
        let knownEnd = entry.finished?.output_sequence ?? entry.outputUpperSequence
        let end = knownEnd ?? snapshotEnd
        guard start >= 0, end >= start, snapshotEnd >= end,
              entry.outputUpperSequence.map({ $0 >= start && end <= $0 }) ?? true else {
            throw HostError(message: localized("history.export.invalid"))
        }
        let query = try statement(database, "SELECT sequence, ts, pipeline, line FROM history_output WHERE session_id=? AND sequence>? AND sequence<=? ORDER BY sequence LIMIT \(maximumRecordsPerSession + 1)")
        defer { sqlite3_finalize(query) }
        guard selected.stamp.withCString({ sqlite3_bind_text(query, 1, $0, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self)) }) == SQLITE_OK,
              sqlite3_bind_int64(query, 2, start) == SQLITE_OK, sqlite3_bind_int64(query, 3, end) == SQLITE_OK else { throw databaseError(database) }
        var retained: [[String: Any]] = []
        var total = 0
        var diagnosticCount = 0
        var phaseCount = 0
        var activityCount = 0
        var fileFailureCount = 0
        var ignoredObservations: [HistoryIgnoredSource] = []
        var phases: [String: PhaseLogPresentation] = [:]
        var activities: [String: GateCheckActivity] = [:]
        while true {
            let result = sqlite3_step(query)
            if result == SQLITE_DONE { break }
            guard result == SQLITE_ROW else { throw databaseError(database) }
            guard total < maximumRecordsPerSession else { throw HostError(message: localized("history.export.limit")) }
            let sequence = sqlite3_column_int64(query, 0)
            guard sqlite3_column_type(query, 0) == SQLITE_INTEGER, sequence > start, sequence <= end else { throw HostError(message: localized("history.export.invalid")) }
            let length = (1...3).reduce(0) { $0 + Int(sqlite3_column_bytes(query, Int32($1))) }
            guard length <= maximumOutputBytes, length <= maximumScanBytes - bytes else { throw HostError(message: localized("history.export.limit")) }
            bytes += length
            total += 1
            let timestamp = try databaseText(query, 1, database: database)
            let pipeline = try databaseText(query, 2, database: database)
            let line = try databaseText(query, 3, database: database)
            guard !timestamp.isEmpty, !pipeline.isEmpty else { throw HostError(message: localized("history.export.invalid")) }
            do {
                if let ignored = try HistoryIgnoredSource.decode(line) {
                    guard ignored.run_id == context.run_id, ignored.pipeline == pipeline.lowercased(),
                          entry.invocations.contains(where: { $0.invocation_id == ignored.invocation_id && $0.run_id == ignored.run_id && $0.pipeline == ignored.pipeline }),
                          ignoredObservations.count < 4_096 else { throw HistoryIgnoredSource.invalid() }
                    ignoredObservations.append(ignored)
                    retained.append(["sequence": sequence, "timestamp": timestamp, "pipeline": pipeline, "line": line,
                        "kind": "ignored_source_observation", "observation": try JSONSerialization.jsonObject(with: ignored.recordedJSON())])
                    continue
                }
                if let failure = try HistoryFileFailure.parse(line, context: context, invocations: entry.invocations, pipeline: pipeline) {
                    fileFailureCount += 1
                    retained.append(["sequence": sequence, "timestamp": timestamp, "pipeline": pipeline, "line": line,
                        "kind": "file_failure_observation", "observation": try JSONSerialization.jsonObject(with: JSONEncoder().encode(failure))])
                    continue
                }
            } catch { throw HostError(message: localized("history.export.invalid")) }
            let normalized = LogTone.message(line)
            var phase = phases[pipeline] ?? PhaseLogPresentation(now: 0)
            if let update = phase.ingest(normalized, now: 0) {
                guard update != .invalid else { throw HostError(message: localized("history.export.invalid")) }
                phases[pipeline] = phase
                if phase.phase == .processing { activities[pipeline] = nil }
                phaseCount += 1
                retained.append(["sequence": sequence, "timestamp": timestamp, "pipeline": pipeline, "line": line,
                    "normalized_message": normalized, "kind": "phase", "phase": phase.phase?.rawValue as Any? ?? NSNull()])
            } else {
                var activity = activities[pipeline] ?? GateCheckActivity()
                if activity.ingest(normalized, now: 0) {
                    guard !activity.invalid else { throw HostError(message: localized("history.export.invalid")) }
                    activities[pipeline] = activity
                    activityCount += 1
                    retained.append(["sequence": sequence, "timestamp": timestamp, "pipeline": pipeline, "line": line,
                        "normalized_message": normalized, "kind": "verification_activity",
                        "phase": phases[pipeline]?.phase?.rawValue as Any? ?? NSNull()])
                    continue
                }
                let tone = LogTone.classify(line)
                guard tone == .warning || tone == .failure else { continue }
                diagnosticCount += 1
                retained.append(["sequence": sequence, "timestamp": timestamp, "pipeline": pipeline, "line": line,
                    "normalized_message": normalized, "kind": tone == .warning ? "warning" : "error",
                    "phase": phases[pipeline]?.phase?.rawValue as Any? ?? NSNull()])
            }
        }
        func nullable<T>(_ value: T?) -> Any { value.map { $0 as Any } ?? NSNull() }
        func media(_ value: HistoryMedia) -> [String: Any] {
            ["active": value.active, "succeeded": nullable(value.succeeded), "skipped": nullable(value.skipped),
             "ignored": nullable(value.ignored), "failed": nullable(value.failed), "unprocessed": nullable(value.unprocessed),
             "exit_code": nullable(value.exit_code)]
        }
        func verification(_ value: HistoryVerification) -> [String: Any] {
            ["schema_version": value.schema_version, "has_warnings": value.has_warnings, "issue_count": value.issue_count,
             "source_count": value.source_count, "optimized_count": value.optimized_count, "skipped_count": value.skipped_count,
             "failed_count": value.failed_count, "source_remaining_count": value.source_remaining_count,
             "verified_deleted_count": value.verified_deleted_count, "count_status": nullable(value.count_status),
             "source_path": nullable(value.source_path), "output_path": nullable(value.output_path),
             "failed_sources_verified": nullable(value.failed_sources_verified),
             "primary_cleanup_complete": nullable(value.primary_cleanup_complete)]
        }
        let contextObject: [String: Any] = ["schema_version": context.schema_version, "inputs": context.inputs,
            "output": nullable(context.output), "backup": nullable(context.backup), "mode": context.mode,
            "dry_run": context.dry_run, "in_place": context.in_place, "shortest_path": context.shortest_path,
            "version": nullable(context.version), "retry": nullable(context.retry), "resume": nullable(context.resume),
            "no_resume": nullable(context.no_resume), "output_sequence": nullable(context.output_sequence), "run_id": nullable(context.run_id)]
        let summaryObject: [String: Any]? = entry.summary.map { value in
            ["schema_version": value.schema_version, "count_scope": value.count_scope, "img": media(value.img), "vid": media(value.vid),
             "integrity": ["state": nullable(value.integrity.state), "issue_count": nullable(value.integrity.issue_count)],
             "failed_files": value.failed_files, "skipped_files": value.skipped_files, "size_invalid": value.sizeInvalid,
             "size": nullable(value.size.map { ["scope": $0.scope, "input_bytes": nullable($0.input_bytes), "output_bytes": nullable($0.output_bytes)] })]
        }
        let finishedObject: [String: Any]? = entry.finished.map {
            ["schema_version": $0.schema_version, "outcome": $0.outcome, "error": nullable($0.error), "output_sequence": nullable($0.output_sequence),
             "completed_with_file_errors": nullable($0.completed_with_file_errors),
             "photos_quarantine_blocked": nullable($0.photos_quarantine_blocked),
             "verification_unavailable": nullable($0.verification_unavailable?.rawValue)]
        }
        let configurations: [[String: Any]] = try entry.configSnapshots.map {
            ["pipeline": $0.pipeline, "package_version": $0.packageVersion,
             "config": try JSONSerialization.jsonObject(with: Data($0.values.utf8)),
             "sources": try JSONSerialization.jsonObject(with: Data($0.sources.utf8))]
        }
        let launches: [[String: Any]] = try entry.invocations.map { invocation in
            guard var object = try JSONSerialization.jsonObject(with: JSONEncoder().encode(invocation)) as? [String: Any] else {
                throw HostError(message: localized("history.export.invalid"))
            }
            object["program_path"] = nullable(invocation.program_path)
            object["binary"] = ["scope": invocation.binary.scope, "bytes": nullable(invocation.binary.bytes),
                "blake3": nullable(invocation.binary.blake3), "diagnostic": nullable(invocation.binary.diagnostic)]
            if let config = entry.invocationConfigs[invocation.invocation_id] {
                object["configuration"] = ["pipeline": config.pipeline, "package_version": config.packageVersion,
                    "config": try JSONSerialization.jsonObject(with: Data(config.values.utf8)),
                    "sources": try JSONSerialization.jsonObject(with: Data(config.sources.utf8))]
            } else { object["configuration"] = NSNull() }
            object["process_observations"] = try entry.workerExecutions[invocation.invocation_id].map {
                try JSONSerialization.jsonObject(with: JSONEncoder().encode($0))
            } ?? NSNull()
            let invalidStorage = entry.invocationEvidenceInvalid || entry.invalidOutputStorageInvocations.contains(invocation.invocation_id)
            object["output_storage_state"] = invalidStorage ? "invalid" : entry.outputStorage[invocation.invocation_id]?.state ?? "not_recorded"
            if let receipt = entry.outputStorage[invocation.invocation_id] {
                guard var storage = try JSONSerialization.jsonObject(with: JSONEncoder().encode(receipt)) as? [String: Any] else {
                    throw HostError(message: localized("history.export.invalid"))
                }
                storage["run_id"] = nullable(receipt.run_id)
                storage["observed_records"] = nullable(receipt.observed_records)
                storage["diagnostic"] = nullable(receipt.diagnostic)
                object["output_storage"] = storage
            } else { object["output_storage"] = NSNull() }
            return object
        }
        let plan: [String: Any]? = entry.inputPlan.map {
            ["schema_version": $0.schema_version, "inputs": $0.inputs.map {
                ["source": $0.source, "output": nullable($0.output), "in_place": $0.in_place, "requires_verification": $0.requires_verification]
            }]
        }
        let ignoredInventory: [String: Any]
        do {
            let rows = try HistoryIgnoredSource.reconcile(ignoredObservations, expected: entry.ignoredByImageWorker)
            ignoredInventory = ["state": "matches_reported_total", "listed_items": rows.count,
                "reported_ignored": nullable(entry.ignoredByImageWorker), "diagnostic": NSNull()]
        } catch {
            ignoredInventory = ["state": ignoredObservations.isEmpty ? "unavailable" : "inconsistent",
                "listed_items": NSNull(), "reported_ignored": nullable(entry.ignoredByImageWorker), "diagnostic": error.localizedDescription]
        }
        var queue = entry.fileQueueCounts?.recordedObject(scope: entry.fileQueueScope)
        if let scope = entry.fileQueueScope, scope.rawValue >= 3 {
            if case .confirmed = entry.fileQueueCounts {
                queue?["rejected_before_spawn_ids"] = entry.rejectedBeforeSpawn.sorted()
                queue?["undispatched_tail_count"] = entry.fileQueueStop.map { $0.queue_total - $0.first_index } ?? 0
            }
            let orderedPlans = entry.filePlans.values.sorted { ($0.queue_index ?? 0) < ($1.queue_index ?? 0) }
            queue?["planned_xmp_by_file"] = try orderedPlans
                .map { ["invocation_id": $0.invocation_id, "source": $0.source.source, "observation": try $0.xmpObservation()] as [String: Any] }
            if scope == .mediaWithAAE {
                queue?["planned_aae_by_file"] = try orderedPlans
                    .map { ["invocation_id": $0.invocation_id, "source": $0.source.source, "observation": try $0.aaeObservation()] as [String: Any] }
            }
            let fidelity = orderedPlans.compactMap { plan -> [String: String]? in
                guard let observation = plan.img_fidelity else { return nil }
                return ["invocation_id": plan.invocation_id, "source": plan.source.source,
                    "content_blake3": plan.source.content_blake3, "source_format": observation.source_format,
                    "source_semantics": observation.source_semantics]
            }
            if !fidelity.isEmpty { queue?["planned_img_fidelity_by_file"] = fidelity }
        }
        let artifact: [String: Any] = ["schema_version": 2, "artifact_kind": "mfb_selected_run_diagnostic",
            "authoritative_state": false, "full_run_manifest": false,
            "exported_at": ISO8601DateFormatter().string(from: Date()), "session_id": entry.stamp,
            "history_entry_id": entry.id, "run_id": nullable(context.run_id), "display_status_key": entry.statusKey,
            "scope": ["output_start_exclusive": start, "output_end_inclusive": end, "known_end_sequence": nullable(knownEnd),
                "end_source": entry.outputEndSource,
                "total_output_rows": total, "retained_output_rows": retained.count, "diagnostic_log_rows": diagnosticCount,
                "phase_control_rows": phaseCount, "verification_activity_rows": activityCount, "file_failure_observation_rows": fileFailureCount,
                "ignored_source_observation_rows": ignoredObservations.count,
                "omitted_non_diagnostic_output_rows": total - retained.count,
                "scan_complete": true, "count_scope": "log_records_not_files", "contains_local_paths_and_diagnostics": true],
            "context": contextObject, "summary": nullable(summaryObject), "finished": nullable(finishedObject),
            "configuration": ["marker_seen": entry.configMarkerSeen, "invocation_count": entry.configInvocationCount, "snapshots": configurations],
            "worker_launches": launches.isEmpty ? NSNull() : launches,
            "standard_img_queue": nullable(entry.fileQueueScope == .images ? queue : nil),
            "standard_media_queue": nullable(entry.fileQueueScope != .images ? queue : nil),
            "output_storage_unbound_invalid": entry.unboundOutputStorageInvalid,
            "input_plan": nullable(plan), "verification": nullable(entry.verification.map(verification)),
            "input_verifications": entry.inputVerifications.mapValues(verification), "ignored_inventory": ignoredInventory,
            "fast_img_delivery": ["invalid": entry.fastDeliveryInvalid, "receipts": try entry.fastDeliveries.map { receipt in
                let encoder = JSONEncoder()
                encoder.keyEncodingStrategy = .convertToSnakeCase
                return try JSONSerialization.jsonObject(with: encoder.encode(receipt))
            }],
            "output_cleanup": try entry.outputCleanupRecord(), "records": retained]
        let data = try JSONSerialization.data(withJSONObject: artifact, options: [.prettyPrinted, .sortedKeys])
        guard data.count <= maximumScanBytes else { throw HostError(message: localized("history.export.limit")) }
        guard sqlite3_exec(database, "COMMIT", nil, nil, nil) == SQLITE_OK else { throw databaseError(database) }
        return data
    }

    private static func databaseAudit(_ database: OpaquePointer, stamp: String, url: URL,
                                      readBytes: inout Int, limited: inout Bool) throws -> HistoryAudit {
        let query = try statement(database, "SELECT ts, event FROM history_events WHERE session_id = ? ORDER BY sequence LIMIT \(maximumRecordsPerSession + 1)")
        defer { sqlite3_finalize(query) }
        guard stamp.withCString({ sqlite3_bind_text(query, 1, $0, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self)) }) == SQLITE_OK
        else { throw databaseError(database) }
        var records: [HistoryRecord?] = []
        var bytes = 0
        var issue: String?
        while true {
            let result = sqlite3_step(query)
            if result == SQLITE_DONE { break }
            if result == SQLITE_TOOBIG {
                issue = localized("history.issue.too_large"); limited = true; break
            }
            guard result == SQLITE_ROW else { throw databaseError(database) }
            guard sqlite3_column_type(query, 0) == SQLITE_TEXT, sqlite3_column_type(query, 1) == SQLITE_TEXT else {
                issue = localized("history.issue.record", records.count + 1); break
            }
            let size = Int(sqlite3_column_bytes(query, 0)) + Int(sqlite3_column_bytes(query, 1))
            guard records.count < maximumRecordsPerSession else {
                issue = localized("history.issue.entry_limit"); limited = true; break
            }
            guard size <= maximumAuditBytes - bytes else {
                issue = localized("history.issue.too_large"); limited = true; break
            }
            guard size <= maximumScanBytes - readBytes else {
                issue = localized("history.issue.scan_limit"); limited = true; break
            }
            bytes += size
            readBytes += size
            do {
                let ts = try databaseText(query, 0, database: database)
                let event = try databaseText(query, 1, database: database)
                records.append(event.hasPrefix("MFB_HISTORY_") ? HistoryRecord(ts: ts, event: event) : nil)
            } catch {
                issue = localized("history.issue.encoding"); break
            }
        }
        let parsed = parse(records: records, stamp: stamp, audit: url)
        guard let issue else { return parsed }
        var entries = parsed.entries
        entries[entries.count - 1].historyRecordsIncomplete = true
        entries[entries.count - 1].issues.append(issue)
        return HistoryAudit(entries: entries, hasEnd: false)
    }

    static func load(directory: URL) throws -> Result {
        let root = directory.standardizedFileURL.resolvingSymlinksInPath()
        let manager = FileManager.default
        var candidates: [Candidate] = []
        var issues: [String] = []
        var inspected = 0
        var limited = false
        var readBytes = 0
        var folderLogs: [String: [URL]] = [:]
        let keys: [URLResourceKey] = [.isDirectoryKey, .isRegularFileKey, .isSymbolicLinkKey, .contentModificationDateKey]
        guard let rootValues = try? root.resourceValues(forKeys: [.isDirectoryKey]), rootValues.isDirectory == true else {
            if !manager.fileExists(atPath: root.path) { return Result(entries: [], issues: [], limited: false) }
            throw HostError(message: localized("history.issue.directory"))
        }
        func scan(_ folder: URL, archived: Bool) throws {
            guard let enumerator = manager.enumerator(at: folder, includingPropertiesForKeys: keys,
                                                       options: [.skipsHiddenFiles, .skipsSubdirectoryDescendants],
                                                       errorHandler: { _, _ in
                issues.append(localized("history.issue.directory")); return false
            }) else { throw HostError(message: localized("history.issue.directory")) }
            var bundles: [URL] = []
            for case let url as URL in enumerator {
                inspected += 1
                guard inspected <= maximumDirectoryItems else { limited = true; break }
                guard let values = try? url.resourceValues(forKeys: Set(keys)) else {
                    if issues.isEmpty { issues.append(localized("history.issue.directory")) }
                    continue
                }
                guard values.isSymbolicLink != true else { continue }
                let name = url.lastPathComponent
                if values.isRegularFile == true, name.hasPrefix("session_audit_"), name.hasSuffix(".jsonl") {
                    let stamp = String(name.dropFirst("session_audit_".count).dropLast(".jsonl".count))
                    guard !stamp.isEmpty else { continue }
                    candidates.append(Candidate(stamp: stamp, url: url, archived: archived,
                                                modified: values.contentModificationDate ?? .distantPast))
                } else if !archived, values.isDirectory == true,
                          name.hasPrefix("Bundle_") || (name.contains("_Bundle_") && !name.hasPrefix("_Bundle_")) {
                    bundles.append(url)
                }
            }
            for bundle in bundles.sorted(by: { $0.lastPathComponent > $1.lastPathComponent }) {
                guard inspected < maximumDirectoryItems else { limited = true; break }
                try scan(bundle, archived: true)
            }
        }
        try scan(root, archived: false)
        let groups = Dictionary(grouping: candidates, by: \.stamp)
        let databaseURL = root.appendingPathComponent("history.sqlite3")
        var database: OpaquePointer?
        defer { if let database { sqlite3_close(database) } }
        var databaseSessions: [String: Date] = [:]
        var legacyStamps = Set(groups.keys)
        if manager.fileExists(atPath: databaseURL.path)
            || (try? databaseURL.resourceValues(forKeys: [.isSymbolicLinkKey]))?.isSymbolicLink == true {
            guard regularFile(databaseURL) else { throw databaseError(nil, "not a regular file") }
            let path = try databasePath(databaseURL)
            guard sqlite3_open_v2(path, &database, SQLITE_OPEN_READONLY | SQLITE_OPEN_NOFOLLOW, nil) == SQLITE_OK,
                  let database else { throw databaseError(database, "open \(path): \(String(cString: sqlite3_errmsg(database))) (\(sqlite3_extended_errcode(database)))") }
            sqlite3_limit(database, SQLITE_LIMIT_LENGTH, Int32(maximumAuditBytes))
            guard sqlite3_exec(database, "BEGIN", nil, nil, nil) == SQLITE_OK else { throw databaseError(database) }
            let version = try statement(database, "PRAGMA user_version")
            defer { sqlite3_finalize(version) }
            guard sqlite3_step(version) == SQLITE_ROW else { throw databaseError(database) }
            let schema = sqlite3_column_int(version, 0)
            guard (1...3).contains(schema) else { throw databaseError(database, "unsupported schema \(schema)") }
            if schema >= 2 {
                let outputSchema = try statement(database, "SELECT sequence, session_id, ts, pipeline, line FROM history_output LIMIT 0")
                sqlite3_finalize(outputSchema)
            }
            let eventSchema = try statement(database, "SELECT sequence, session_id, ts, event FROM history_events LIMIT 0")
            sqlite3_finalize(eventSchema)
            let removalTable = try statement(database, "SELECT type FROM sqlite_master WHERE name='history_removed_sessions_v1'")
            let removalResult = sqlite3_step(removalTable)
            var hasRemovedSessions = false
            if removalResult == SQLITE_ROW {
                hasRemovedSessions = try databaseText(removalTable, 0, database: database) == "table"
                guard hasRemovedSessions, sqlite3_step(removalTable) == SQLITE_DONE else {
                    sqlite3_finalize(removalTable); throw databaseError(database, "invalid removal registry")
                }
            } else if removalResult != SQLITE_DONE {
                sqlite3_finalize(removalTable); throw databaseError(database)
            }
            sqlite3_finalize(removalTable)
            if hasRemovedSessions {
                let columns = try statement(database, "PRAGMA table_info(history_removed_sessions_v1)")
                defer { sqlite3_finalize(columns) }
                guard sqlite3_step(columns) == SQLITE_ROW,
                      try databaseText(columns, 1, database: database) == "session_id",
                      try databaseText(columns, 2, database: database).uppercased() == "TEXT",
                      sqlite3_column_int(columns, 3) == 1, sqlite3_column_int(columns, 5) == 1,
                      sqlite3_step(columns) == SQLITE_DONE else { throw databaseError(database, "unsupported removal registry") }
            }
            let retainedSessions = hasRemovedSessions
                ? " WHERE NOT EXISTS (SELECT 1 FROM history_removed_sessions_v1 r WHERE r.session_id=history_sessions.session_id)" : ""
            let sessions = try statement(database, "SELECT session_id, updated_at FROM history_sessions\(retainedSessions) ORDER BY updated_at DESC, session_id DESC LIMIT \(maximumSessions + 1)")
            defer { sqlite3_finalize(sessions) }
            let formatter = ISO8601DateFormatter()
            let fractionalFormatter = ISO8601DateFormatter()
            fractionalFormatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
            while true {
                let result = sqlite3_step(sessions)
                if result == SQLITE_DONE { break }
                guard result == SQLITE_ROW else { throw databaseError(database) }
                if databaseSessions.count == maximumSessions { limited = true; break }
                guard sqlite3_column_type(sessions, 0) == SQLITE_TEXT, sqlite3_column_type(sessions, 1) == SQLITE_TEXT,
                      sqlite3_column_bytes(sessions, 0) <= 1_024, sqlite3_column_bytes(sessions, 1) <= 128 else {
                    throw databaseError(database, "invalid session record")
                }
                let stamp = try databaseText(sessions, 0, database: database)
                let updated = try databaseText(sessions, 1, database: database)
                guard !stamp.isEmpty, !stamp.contains("\0"), databaseSessions[stamp] == nil,
                      let date = fractionalFormatter.date(from: updated) ?? formatter.date(from: updated) else {
                    throw databaseError(database, "invalid session record")
                }
                databaseSessions[stamp] = date
            }
            let retiredMembership = hasRemovedSessions ? " UNION ALL SELECT 1 FROM history_removed_sessions_v1 WHERE session_id=?1" : ""
            let membership = try statement(database, "SELECT 1 FROM history_sessions WHERE session_id = ?1\(retiredMembership) LIMIT 1")
            defer { sqlite3_finalize(membership) }
            for stamp in groups.keys {
                sqlite3_reset(membership)
                guard stamp.withCString({ sqlite3_bind_text(membership, 1, $0, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self)) }) == SQLITE_OK
                else { throw databaseError(database) }
                let result = sqlite3_step(membership)
                if result == SQLITE_ROW { legacyStamps.remove(stamp) }
                else if result != SQLITE_DONE { throw databaseError(database) }
            }
        }
        let stamps = legacyStamps.union(databaseSessions.keys).sorted { left, right in
            let leftDate = databaseSessions[left] ?? groups[left]!.map(\.modified).max() ?? .distantPast
            let rightDate = databaseSessions[right] ?? groups[right]!.map(\.modified).max() ?? .distantPast
            return leftDate == rightDate ? left > right : leftDate > rightDate
        }
        if stamps.count > maximumSessions { limited = true }
        var databaseAudits: [String: HistoryAudit] = [:]
        if let connection = database {
            for stamp in stamps.prefix(maximumSessions) where databaseSessions[stamp] != nil {
                guard readBytes < maximumScanBytes else { limited = true; break }
                databaseAudits[stamp] = try databaseAudit(connection, stamp: stamp, url: databaseURL,
                                                        readBytes: &readBytes, limited: &limited)
            }
            guard sqlite3_exec(connection, "COMMIT", nil, nil, nil) == SQLITE_OK else { throw databaseError(connection) }
            guard sqlite3_close(connection) == SQLITE_OK else { throw databaseError(connection) }
            database = nil
        }
        var entries: [HistoryEntry] = []
        for stamp in stamps.prefix(maximumSessions) {
            if databaseSessions[stamp] == nil, readBytes >= maximumScanBytes { limited = true; continue }
            let options = (groups[stamp] ?? []).sorted {
                if $0.archived != $1.archived { return $0.archived }
                return $0.url.path < $1.url.path
            }
            if options.count > maximumAuditsPerSession { limited = true }
            var selected: (Candidate, HistoryAudit)?
            var conflictingCopies = false
            if databaseSessions[stamp] != nil {
                guard let audit = databaseAudits[stamp] else { limited = true; continue }
                let candidate = options.first ?? Candidate(stamp: stamp, url: databaseURL, archived: false,
                                                            modified: databaseSessions[stamp]!)
                selected = (candidate, audit)
            }
            for candidate in options.prefix(databaseSessions[stamp] == nil ? maximumAuditsPerSession : 0) {
                guard readBytes < maximumScanBytes else { limited = true; break }
                let audit: HistoryAudit
                do {
                    let handle = try FileHandle(forReadingFrom: candidate.url)
                    defer { try? handle.close() }
                    let allowed = min(maximumAuditBytes + 1, maximumScanBytes - readBytes)
                    let data = try handle.read(upToCount: allowed) ?? Data()
                    readBytes += data.count
                    if allowed < maximumAuditBytes + 1 && data.count == allowed {
                        limited = true
                        var entry = HistoryEntry(id: stamp + ":0", stamp: stamp, audit: candidate.url, timestamp: stamp)
                        entry.issues = [localized("history.issue.scan_limit")]
                        audit = HistoryAudit(entries: [entry], hasEnd: false)
                    } else {
                        audit = parse(data: data, stamp: stamp, audit: candidate.url)
                    }
                } catch {
                    var entry = HistoryEntry(id: stamp + ":0", stamp: stamp, audit: candidate.url, timestamp: stamp)
                    entry.issues = [localized("history.issue.read")]
                    audit = HistoryAudit(entries: [entry], hasEnd: false)
                }
                if let previous = selected {
                    for (left, right) in zip(previous.1.entries, audit.entries) {
                        if let a = left.context, let b = right.context, a != b { conflictingCopies = true }
                        if let a = left.summary, let b = right.summary, a != b { conflictingCopies = true }
                        if let a = left.verification, let b = right.verification, a != b { conflictingCopies = true }
                        if let a = left.inputPlan, let b = right.inputPlan, a != b { conflictingCopies = true }
                        if !left.fastDeliveries.isEmpty && !right.fastDeliveries.isEmpty,
                           left.fastDeliveries.sorted(by: { ($0.sourceDirectory ?? "") < ($1.sourceDirectory ?? "") })
                            != right.fastDeliveries.sorted(by: { ($0.sourceDirectory ?? "") < ($1.sourceDirectory ?? "") }) {
                            conflictingCopies = true
                        }
                        for (source, receipt) in left.inputVerifications {
                            if let other = right.inputVerifications[source], receipt != other { conflictingCopies = true }
                        }
                        if !left.configSet.isEmpty && !right.configSet.isEmpty,
                           !left.configSet.isSubset(of: right.configSet), !right.configSet.isSubset(of: left.configSet) {
                            conflictingCopies = true
                        }
                        if let a = left.finished, let b = right.finished, a != b { conflictingCopies = true }
                    }
                    if audit.entries.count > previous.1.entries.count { selected = (candidate, audit) }
                    else if audit.entries.count == previous.1.entries.count, audit.hasEnd && !previous.1.hasEnd {
                        selected = (candidate, audit)
                    } else if audit.entries.count == previous.1.entries.count, audit.hasEnd == previous.1.hasEnd {
                        if audit.evidenceWeight > previous.1.evidenceWeight
                            || (audit.evidenceWeight == previous.1.evidenceWeight && candidate.archived && !previous.0.archived) {
                            selected = (candidate, audit)
                        }
                    }
                } else { selected = (candidate, audit) }
            }
            if let selected {
                let folder = selected.0.url.deletingLastPathComponent()
                let cacheKey = folder.path + ":" + stamp
                if folderLogs[cacheKey] == nil {
                    var logs: [URL] = []
                    if let enumerator = manager.enumerator(at: folder, includingPropertiesForKeys: [.isRegularFileKey, .isSymbolicLinkKey],
                                                           options: [.skipsHiddenFiles, .skipsSubdirectoryDescendants]) {
                        var count = 0
                        for case let url as URL in enumerator {
                            count += 1
                            if count > maximumDirectoryItems { limited = true; break }
                            if url.lastPathComponent.hasPrefix("MFB_"), url.lastPathComponent.hasSuffix("_\(stamp).log"), regularFile(url) {
                                logs.append(url)
                            }
                        }
                    }
                    logs.sort { $0.lastPathComponent < $1.lastPathComponent }
                    let verbose = folder.appendingPathComponent("verbose_\(stamp).log")
                    if regularFile(verbose) { logs.append(verbose) }
                    folderLogs[cacheKey] = logs
                }
                entries += selected.1.entries.reversed().map { original in
                    var entry = original
                    if conflictingCopies {
                        entry.context = nil
                        entry.summary = nil
                        entry.verification = nil
                        entry.inputPlan = nil
                        entry.inputVerifications = [:]
                        entry.configSnapshots = []
                        entry.configSet = []
                        entry.configInvocationCount = 0
                        entry.configMarkerSeen = true
                        entry.invocations = []
                        entry.invocationConfigs = [:]
                        entry.invocationEvidenceInvalid = true
                        entry.finished = nil
                        entry.issues.append(localized("history.issue.conflicting_copies"))
                    }
                    entry.logs = folderLogs[cacheKey] ?? []
                    return entry
                }
            }
        }
        return Result(entries: entries, issues: issues, limited: limited)
    }

}

private enum HistoryParseError: Error { case invalid }

private final class HistoryDiagnosticStaging {
    private let directory: Int32
    private let parent: URL
    private let temporaryName: String
    private let destinationName: String
    private var pending = true

    private init(directory: Int32, parent: URL, temporaryName: String, destinationName: String) {
        self.directory = directory
        self.parent = parent
        self.temporaryName = temporaryName
        self.destinationName = destinationName
    }

    private static func ioError(_ operation: String) -> NSError {
        let code = errno
        return NSError(domain: NSPOSIXErrorDomain, code: Int(code),
            userInfo: [NSLocalizedDescriptionKey: operation + ": " + String(cString: strerror(code))])
    }

    private static func rejectGitWorkspace(_ parent: URL) throws {
        var ancestor = parent
        while true {
            var info = stat()
            if lstat(ancestor.appendingPathComponent(".git").path, &info) == 0 {
                throw HostError(message: localized("history.export.workspace"))
            }
            guard errno == ENOENT else { throw ioError("inspect diagnostic export workspace") }
            if ancestor.path == "/" { return }
            ancestor.deleteLastPathComponent()
        }
    }

    static func prepare(_ data: Data, destination: URL) throws -> HistoryDiagnosticStaging {
        guard destination.isFileURL, destination.path.hasPrefix("/"), !destination.path.contains("\0"),
              !["", ".", ".."].contains(destination.lastPathComponent), !data.isEmpty else {
            throw HostError(message: localized("history.export.invalid"))
        }
        let parent = URL(fileURLWithPath: try HistoryStore.databasePath(destination)).deletingLastPathComponent()
        try rejectGitWorkspace(parent)
        let directory = Darwin.open(parent.path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW)
        guard directory >= 0 else { throw ioError("open export directory") }
        let name = destination.lastPathComponent
        var existing = stat()
        if fstatat(directory, name, &existing, AT_SYMLINK_NOFOLLOW) == 0 {
            Darwin.close(directory)
            throw HostError(message: localized("history.export.exists"))
        }
        guard errno == ENOENT else {
            let error = ioError("inspect export destination")
            Darwin.close(directory)
            throw error
        }
        let temporaryName = ".mfb-diagnostic-" + UUID().uuidString + ".tmp"
        var file = openat(directory, temporaryName, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, S_IRUSR | S_IWUSR)
        guard file >= 0 else {
            let error = ioError("create export staging file")
            Darwin.close(directory)
            throw error
        }
        let staging = HistoryDiagnosticStaging(directory: directory, parent: parent, temporaryName: temporaryName, destinationName: name)
        defer {
            if file >= 0, Darwin.close(file) != 0 { fputs("MFB: failed to close diagnostic staging file\n", stderr) }
        }
        try data.withUnsafeBytes { buffer in
            guard let base = buffer.baseAddress else { throw HostError(message: localized("history.export.invalid")) }
            var written = 0
            while written < buffer.count {
                let count = Darwin.write(file, base.advanced(by: written), buffer.count - written)
                if count < 0, errno == EINTR { continue }
                guard count > 0 else { throw ioError("write diagnostic staging file") }
                written += count
            }
        }
        guard fsync(file) == 0 else { throw ioError("flush diagnostic staging file") }
        let descriptor = file
        file = -1
        guard Darwin.close(descriptor) == 0 else { throw ioError("close diagnostic staging file") }
        return staging
    }

    func publish() throws {
        guard pending else { throw HostError(message: localized("history.export.invalid")) }
        try Self.rejectGitWorkspace(parent)
        var opened = stat()
        var current = stat()
        guard fstat(directory, &opened) == 0, lstat(parent.path, &current) == 0,
              current.st_mode & S_IFMT == S_IFDIR, opened.st_dev == current.st_dev, opened.st_ino == current.st_ino else {
            throw HostError(message: localized("history.export.invalid"))
        }
        guard renameatx_np(directory, temporaryName, directory, destinationName, UInt32(RENAME_EXCL)) == 0 else {
            if errno == EEXIST { throw HostError(message: localized("history.export.exists")) }
            throw Self.ioError("publish diagnostic export")
        }
        pending = false
    }

    func discard() throws {
        guard pending else { return }
        guard unlinkat(directory, temporaryName, 0) == 0 || errno == ENOENT else { throw Self.ioError("remove diagnostic staging file") }
        pending = false
    }

    deinit {
        do { try discard() }
        catch { fputs("MFB: diagnostic staging cleanup failed: \(error.localizedDescription)\n", stderr) }
        if Darwin.close(directory) != 0 { fputs("MFB: failed to close diagnostic export directory\n", stderr) }
    }
}

private final class HistoryResultCell: NSTableCellView {
    var resultColor: NSColor = .labelColor {
        didSet { updateTextColor() }
    }
    override var backgroundStyle: NSView.BackgroundStyle {
        didSet { updateTextColor() }
    }
    private func updateTextColor() {
        textField?.textColor = backgroundStyle == .emphasized ? .labelColor : resultColor
    }
}

private struct HistoryRunSelection: Codable, Hashable {
    let session_id: String
    let run_id: String
}

private struct HistoryRemovalRequest: Encodable {
    static let maximumRuns = 128
    let schema_version = 1
    let runs: [HistoryRunSelection]?
    let force_sessions: [String]?
    var snapshot_token: String?

    var isForced: Bool { force_sessions != nil }

    init(entries: [HistoryEntry], directory: URL, force: Bool = false) throws {
        guard !entries.isEmpty, entries.count <= Self.maximumRuns else { throw HostError(message: localized("history.remove.unsupported")) }
        if force {
            let sessions = Set(entries.map(\.stamp))
            guard sessions.allSatisfy(validHistoryIdentity) else { throw HostError(message: localized("history.remove.unsupported")) }
            force_sessions = sessions.sorted()
            runs = nil
            return
        }
        let selected = try entries.map { entry in
            guard !entry.legacy, entry.finished != nil, entry.hasStoredOutput,
                  entry.audit.standardizedFileURL == directory.appendingPathComponent("history.sqlite3").standardizedFileURL,
                  validHistoryIdentity(entry.stamp), let run = entry.context?.run_id, validHistoryIdentity(run) else {
                throw HostError(message: localized("history.remove.unsupported"))
            }
            return HistoryRunSelection(session_id: entry.stamp, run_id: run)
        }
        guard Set(selected).count == selected.count, Set(selected.map(\.run_id)).count == selected.count else {
            throw HostError(message: localized("history.remove.unsupported"))
        }
        runs = selected
        force_sessions = nil
    }

    func arguments(directory: URL) throws -> [String] {
        let encoded = try JSONEncoder().encode(self)
        guard encoded.count <= 65536 else { throw HostError(message: localized("history.remove.unsupported")) }
        return ["--history-directory", directory.path,
                snapshot_token == nil ? "--history-cleanup-preview" : "--history-cleanup",
                String(decoding: encoded, as: UTF8.self)] + (snapshot_token == nil ? [] : ["--yes"]) + ["--json"]
    }
}

private struct HistoryRemovalArtifact: Codable {
    let path: String
    let scope: String
    let status: String
    let reason: String

    var valid: Bool { path.hasPrefix("/") && !path.contains("\0") && !scope.isEmpty && !reason.isEmpty }
}

private struct HistoryRemovalPreview: Codable {
    let schema_version: Int
    let kind: String
    let source: String
    let snapshot_token: String
    let runs: [HistoryRunSelection]?
    let event_rows: UInt64
    let output_rows: UInt64
    let event_bytes: UInt64?
    let output_bytes: UInt64?
    let artifacts: [HistoryRemovalArtifact]?
    let can_execute: Bool?
    let external_log_scope: String?
    var force_sessions: [String]? = nil
    var retained_artifacts: [HistoryRemovalArtifact]? = nil

    var listedArtifacts: [HistoryRemovalArtifact] { artifacts ?? retained_artifacts ?? [] }

    static func decode(_ data: Data, request: HistoryRemovalRequest, directory: URL) throws -> Self {
        let preview = try JSONDecoder().decode(Self.self, from: data)
        guard preview.schema_version == 1, preview.source.hasPrefix("/"), !preview.source.contains("\0"),
              URL(fileURLWithPath: preview.source).standardizedFileURL == directory.resolvingSymlinksInPath().appendingPathComponent("history.sqlite3").standardizedFileURL,
              preview.snapshot_token.utf8.count == 64, preview.snapshot_token.utf8.allSatisfy({ (48...57).contains($0) || (97...102).contains($0) }),
              [preview.event_rows, preview.output_rows].allSatisfy({ $0 <= UInt64(Int64.max) }) else {
            throw HostError(message: localized("history.remove.invalid"))
        }
        if let sessions = request.force_sessions {
            guard preview.kind == "history_force_cleanup_preview", preview.runs == nil,
                  preview.force_sessions == sessions, let retained = preview.retained_artifacts,
                  retained.count <= sessions.count * 5,
                  retained.allSatisfy({ $0.valid && $0.status == "retained" }) else {
                throw HostError(message: localized("history.remove.invalid"))
            }
            return preview
        }
        guard preview.kind == "history_cleanup_preview", preview.can_execute == true,
              preview.force_sessions == nil, let requested = request.runs, let runs = preview.runs,
              runs.count == requested.count, Set(runs) == Set(requested),
              preview.external_log_scope == "registered_session_logs_only",
              let eventBytes = preview.event_bytes, let outputBytes = preview.output_bytes,
              [eventBytes, outputBytes].allSatisfy({ $0 <= UInt64(Int64.max) }),
              preview.event_rows >= UInt64(requested.count * 2), let artifacts = preview.artifacts,
              artifacts.count <= requested.count * 5,
              artifacts.allSatisfy({ $0.valid && ["delete", "retained"].contains($0.status)
                   && ["registered_file", "registered_file_problem", "unregistered_external_logs", "unverified_archive"].contains($0.scope)
                  && ($0.status != "delete" || $0.scope == "registered_file") }) else {
            throw HostError(message: localized("history.remove.invalid"))
        }
        return preview
    }

    func detail(privacy: Bool, selectedBatches: [String] = []) -> String {
        let artifacts = listedArtifacts
        var rows = [localized(force_sessions == nil ? "history.remove.scope" : "history.force.scope"),
            force_sessions.map { localized("history.force.counts", $0.count, event_rows, output_rows) }
                ?? localized("history.remove.counts", runs?.count ?? 0, event_rows, output_rows),
            localized("history.remove.artifacts", artifacts.filter { $0.status == "delete" }.count,
                      artifacts.filter { $0.status == "retained" }.count)]
        if !selectedBatches.isEmpty { rows += [""] + selectedBatches }
        for artifact in artifacts {
            rows.append("\n" + localized(artifact.status == "delete" ? "history.remove.confirm" : "history.remove.retained")
                + ": " + DisplayPrivacy.path(artifact.path, hidden: privacy, problem: artifact.scope == "registered_file_problem") + "\n" + artifact.reason)
        }
        return rows.joined(separator: "\n")
    }
}

private struct HistoryRemovalReceipt: Codable {
    let schema_version: Int
    let kind: String
    let status: String
    let database_committed: Bool
    let removed_runs: UInt64?
    let event_rows: UInt64
    let output_rows: UInt64
    let removed_artifacts: UInt64?
    let retained_artifacts: [HistoryRemovalArtifact]
    let failed_artifacts: [HistoryRemovalArtifact]
    var force_sessions: [String]? = nil

    var title: String {
        if let sessions = force_sessions {
            return localized(status == "completed" ? "history.force.completed" : "history.force.partial", sessions.count)
        }
        return localized(status == "completed" ? "history.remove.completed" : "history.remove.partial",
                         removed_runs ?? 0, removed_artifacts ?? 0)
    }

    static func decode(_ data: Data, preview: HistoryRemovalPreview) throws -> Self {
        let receipt = try JSONDecoder().decode(Self.self, from: data)
        guard receipt.schema_version == 1, receipt.database_committed,
              ["completed", "partial"].contains(receipt.status), receipt.event_rows == preview.event_rows,
              receipt.output_rows == preview.output_rows else { throw HostError(message: localized("history.remove.invalid")) }
        if let sessions = preview.force_sessions {
            guard receipt.kind == "history_force_cleanup_receipt", receipt.force_sessions == sessions,
                  receipt.retained_artifacts.allSatisfy({ artifact in
                      artifact.valid && artifact.status == "retained" && preview.listedArtifacts.contains {
                          $0.path == artifact.path && $0.scope == artifact.scope && $0.reason == artifact.reason
                      }
                  }),
                  receipt.failed_artifacts.allSatisfy({ $0.valid && $0.status == "failed" }),
                  receipt.retained_artifacts.count <= preview.listedArtifacts.count,
                  receipt.failed_artifacts.count <= sessions.count * 5 + 2,
                  receipt.status == "partial" || receipt.failed_artifacts.isEmpty else {
                throw HostError(message: localized("history.remove.invalid"))
            }
            return receipt
        }
        guard receipt.kind == "history_cleanup_receipt", receipt.force_sessions == nil,
              let runs = preview.runs, let artifacts = preview.artifacts, let removed = receipt.removed_artifacts,
              receipt.removed_runs == UInt64(runs.count),
              removed <= UInt64(artifacts.filter { $0.status == "delete" }.count),
              receipt.retained_artifacts.count <= artifacts.count,
              receipt.failed_artifacts.count <= artifacts.count + 2,
              receipt.retained_artifacts.allSatisfy({ artifact in
                  artifact.valid && artifact.status == "retained" && artifacts.contains {
                      $0.status == "retained" && $0.path == artifact.path && $0.scope == artifact.scope && $0.reason == artifact.reason
                  }
              }),
              receipt.failed_artifacts.allSatisfy({ $0.valid && $0.status == "failed"
                   && ["registered_file", "ownership_registry", "archive_directory", "database_privacy"].contains($0.scope) }),
              removed + UInt64(receipt.failed_artifacts.filter { $0.scope == "registered_file" }.count)
                  == UInt64(artifacts.filter { $0.status == "delete" }.count),
              (receipt.status == "completed") == (receipt.failed_artifacts.isEmpty
                   && !receipt.retained_artifacts.contains { $0.scope != "unregistered_external_logs" }) else {
            throw HostError(message: localized("history.remove.invalid"))
        }
        return receipt
    }

    func detail(privacy: Bool) -> String {
        ([title]
            + (retained_artifacts + failed_artifacts).map { artifact in
                "\n" + localized(artifact.status == "failed" ? "history.remove.failed" : "history.remove.retained") + ": "
                    + DisplayPrivacy.path(artifact.path, hidden: privacy, problem: artifact.status == "failed" || artifact.scope == "registered_file_problem")
                    + "\n" + artifact.reason
            }).joined(separator: "\n")
    }
}

private struct HistoryRemovalEvidenceError: LocalizedError {
    let detail: String
    var errorDescription: String? { detail }

    static func matches(_ detail: String) -> Bool {
        [
            "History cleanup snapshot exceeds its bounded read budget",
            "History run identity is missing, duplicated or ambiguous",
            "History event has no authoritative run identity",
            "History event is outside its uniquely bound run",
            "selected History run is unfinished, absent or ambiguous"
        ].contains { detail.hasPrefix("Error: " + $0) }
    }
}

private func historyRemovalOutput(_ request: HistoryRemovalRequest, directory: URL) throws -> Data {
    guard let binary = ProcessorLocator.resolveTool(named: "cache_cleaner") else {
        throw HostError(message: localized("settings.cache.backend_missing"))
    }
    // Preview streams the selected output. Removal must finish its transaction and report recovery paths.
    do {
        return try settingsToolOutput(binary, arguments: request.arguments(directory: directory), timeout: nil)
    } catch let error as HostError where error.localizedDescription.hasPrefix("Error: MFB_HISTORY_CLEANUP_MEDIA_BUSY:") {
        throw HostError(message: localized("history.remove.media_busy"))
    } catch let error as HostError where error.localizedDescription.hasPrefix("Error: MFB_HISTORY_CLEANUP_BUSY:") {
        throw HostError(message: localized("history.remove.busy"))
    } catch let error as HostError where !request.isForced && request.snapshot_token == nil
        && HistoryRemovalEvidenceError.matches(error.localizedDescription) {
        throw HistoryRemovalEvidenceError(detail: error.localizedDescription)
    }
}

private struct HistoryReadOnlyAccessReceipt: Decodable {
    let schema_version: Int
    let kind: String
    let source: String
    let history_schema_version: Int

    static func validate(_ data: Data, directory: URL) throws {
        let value = try JSONDecoder().decode(Self.self, from: data)
        guard value.schema_version == 1, value.kind == "history_readonly_access",
              value.source == (try HistoryStore.databasePath(directory.appendingPathComponent("history.sqlite3"))),
              (1...3).contains(value.history_schema_version) else {
            throw HostError(message: localized("history.issue.read"))
        }
    }
}

private func prepareHistoryReadOnlyAccess(directory: URL) throws {
    guard ApplicationSession.current?.isDebug != true else {
        throw HostError(message: localized("history.issue.read"))
    }
    guard let binary = ProcessorLocator.resolveTool(named: "cache_cleaner") else {
        throw HostError(message: localized("settings.cache.backend_missing"))
    }
    let output = try settingsToolOutput(binary, arguments: ["--history-prepare-readonly", "--history-directory", directory.path, "--json"], timeout: 10)
    try HistoryReadOnlyAccessReceipt.validate(output, directory: directory)
}

private func historyRemovalFixtureOutput(_ request: HistoryRemovalRequest, directory: URL) throws -> Data {
    let retained = HistoryRemovalArtifact(path: directory.path, scope: "unregistered_external_logs", status: "retained",
        reason: "Synthetic example: older logs have no ownership record and are kept.")
    let path = directory.resolvingSymlinksInPath().appendingPathComponent("history.sqlite3").path
    let runs = request.runs ?? []
    if let sessions = request.force_sessions {
        if request.snapshot_token != nil {
            return try JSONEncoder().encode(HistoryRemovalReceipt(schema_version: 1, kind: "history_force_cleanup_receipt",
                status: "completed", database_committed: true, removed_runs: nil, event_rows: 0, output_rows: 0,
                removed_artifacts: nil, retained_artifacts: [retained], failed_artifacts: [], force_sessions: sessions))
        }
        return try JSONEncoder().encode(HistoryRemovalPreview(schema_version: 1, kind: "history_force_cleanup_preview",
            source: path, snapshot_token: String(repeating: "a", count: 64), runs: nil, event_rows: 0, output_rows: 0,
            event_bytes: nil, output_bytes: nil, artifacts: nil, can_execute: nil, external_log_scope: nil,
            force_sessions: sessions, retained_artifacts: [retained]))
    }
    let eventRows = UInt64(runs.count * 4)
    let outputRows = UInt64(runs.count * 8)
    if request.snapshot_token != nil {
        return try JSONEncoder().encode(HistoryRemovalReceipt(schema_version: 1, kind: "history_cleanup_receipt",
            status: "completed", database_committed: true, removed_runs: UInt64(runs.count),
            event_rows: eventRows, output_rows: outputRows, removed_artifacts: 1,
            retained_artifacts: [retained], failed_artifacts: []))
    }
    return try JSONEncoder().encode(HistoryRemovalPreview(schema_version: 1, kind: "history_cleanup_preview",
        source: path,
        snapshot_token: String(repeating: "a", count: 64), runs: runs,
        event_rows: eventRows, output_rows: outputRows, event_bytes: 1024, output_bytes: 4096,
        artifacts: [HistoryRemovalArtifact(path: directory.appendingPathComponent("Private holiday photographs.log").path,
            scope: "registered_file", status: "delete", reason: "Synthetic owned log"), retained],
        can_execute: true, external_log_scope: "registered_session_logs_only"))
}

final class ProcessingHistoryPanel: NSWindowController, NSTableViewDataSource, NSTableViewDelegate, NSSearchFieldDelegate, NSWindowDelegate {
    private let table = NSTableView()
    private let emptyState = NSStackView()
    private let emptyTitle = NSTextField(labelWithString: "")
    private let emptyHint = NSTextField(wrappingLabelWithString: "")
    private let search = NSSearchField()
    private let filter = NSSegmentedControl(labels: ["", ""], trackingMode: .selectOne, target: nil, action: nil)
    private let detail = NSTextView()
    private let detailMode = NSSegmentedControl(labels: ["", "", "", "", ""], trackingMode: .selectOne, target: nil, action: nil)
    private let ignoredView = HistoryIgnoredView()
    private var ignoredSources: [HistoryIgnoredSource]?
    private let outputFilter = NSSegmentedControl(labels: ["", ""], trackingMode: .selectOne, target: nil, action: nil)
    private let failedTable = NSTableView()
    private let failedSearch = NSSearchField()
    private let failedStatus = NSTextField(wrappingLabelWithString: "")
    private var failedStatusBase = ""
    private let failedContent = NSStackView()
    private var failedCopyButton = NSButton()
    private var failedRevealButton = NSButton()
    private var failedDetailsButton = NSButton()
    private var failedPaths: [String] = []
    private struct FailureSourceKey: Hashable {
        let runID: String
        let invocationID: String
        let pipeline: String
        let sourcePath: String
        let absolutePath: String?

        init(_ failure: HistoryFileFailure) {
            runID = failure.run_id
            invocationID = failure.invocation_id
            pipeline = failure.pipeline
            sourcePath = failure.source_path
            absolutePath = failure.absolute_path
        }

        var ordering: [String] { [sourcePath, absolutePath ?? "", runID, invocationID, pipeline] }

        func matchesPathAcrossInvocations(_ failure: HistoryFileFailure) -> Bool {
            guard let absolutePath, let otherAbsolute = failure.absolute_path else { return false }
            return failure.run_id == runID && failure.pipeline == pipeline && failure.invocation_id != invocationID
                && sourcePath.utf8.elementsEqual(failure.source_path.utf8)
                && absolutePath.utf8.elementsEqual(otherAbsolute.utf8)
        }

        static func == (lhs: Self, rhs: Self) -> Bool {
            lhs.runID == rhs.runID && lhs.invocationID == rhs.invocationID && lhs.pipeline == rhs.pipeline
                && lhs.sourcePath.utf8.elementsEqual(rhs.sourcePath.utf8)
                && lhs.absolutePath.map { Data($0.utf8) } == rhs.absolutePath.map { Data($0.utf8) }
        }

        func hash(into hasher: inout Hasher) {
            hasher.combine(runID); hasher.combine(invocationID); hasher.combine(pipeline)
            hasher.combine(Data(sourcePath.utf8)); hasher.combine(absolutePath.map { Data($0.utf8) })
        }
    }
    private struct FailureObservation {
        let failure: HistoryFileFailure
        var repetitions = 1
        var lastSequence: Int64?

        var sequenceLabel: String? {
            guard let first = failure.outputSequence, let last = lastSequence else { return nil }
            return localized("history.file_failure.detail.sequence", first, last)
        }

        static func group(_ failures: [HistoryFileFailure]) -> [Self] {
            var indices: [HistoryFileFailure: Int] = [:]
            var observations: [Self] = []
            for failure in failures {
                if let index = indices[failure] {
                    observations[index].repetitions += 1
                    observations[index].lastSequence = failure.outputSequence
                } else {
                    indices[failure] = observations.count
                    observations.append(Self(failure: failure, lastSequence: failure.outputSequence))
                }
            }
            return observations
        }
    }
    private struct FailureDisplayRow {
        let path: String
        let absolutePath: String?
        let reason: String
        let source: FailureSourceKey?
        let observations: [FailureObservation]

        var searchable: String {
            ([path, absolutePath ?? "", reason] + observations.flatMap { observation in
                let failure = observation.failure
                return [failure.run_id, failure.invocation_id, failure.pipeline, failure.source_path,
                        failure.absolute_path ?? "", failure.message, failure.reason_code ?? "", failure.userReason,
                        failure.failure_phase?.label ?? "", failure.detected_format?.label ?? ""]
            }).joined(separator: "\n")
        }
    }
    private static func failureRowReason(_ observations: [FailureObservation]) -> String {
        let reason = observations.count == 1 ? observations[0].failure.userReason
            : localized("history.file_failure.reason.multiple", observations.count)
        let phases = observations.compactMap { $0.failure.failure_phase }
        guard !phases.isEmpty else { return reason }
        var labels: [String] = []
        for phase in observations.map(\.failure.failure_phase) {
            let label = phase?.label ?? localized("result.unknown")
            if !labels.contains(label) { labels.append(label) }
        }
        return labels.joined(separator: " / ") + " · " + reason
    }
    private var failureDisplayRows: [FailureDisplayRow] = []
    private var failureDetailAlert: NSAlert?
    private var failureDetailGeneration = UUID()
    private var cleanupDetailAlert: NSAlert?
    private var cleanupDetailGeneration = UUID()
    private var detailScroll = NSScrollView()
    private var outputNavigation = NSStackView()
    private var olderButton = NSButton()
    private var newerButton = NSButton()
    private var outputPage: HistoryStore.Output?
    private var outputLoading = false
    private var batchIssueResult: HistoryStore.BatchIssues?
    private var comparisonIssues: [HistoryStore.BatchIssues]?
    private var issueScanControl: HistoryStore.IssueScanControl?
    private var issueScanIsIgnored = false
    private var issueGeneration = UUID()
    private let status = NSTextField(wrappingLabelWithString: "")
    private let progress = NSProgressIndicator()
    private let splitController = NSSplitViewController()
    private var split: NSSplitView { splitController.splitView }
    private var refreshButton = NSButton()
    private var logButton = NSButton()
    private var revealButton = NSButton()
    private var copyButton = NSButton()
    private var exportButton = NSButton()
    private var cleanupButton = NSButton()
    private var retryFailedButton = NSButton()
    var onRetryFailed: ((FastImgFailedRetrySelection) -> Void)?
    var onRecoverCleanup: ((FastImgCleanupRecoverySelection) -> Void)?
    var canRecoverCleanup: () -> Bool = { ApplicationSession.current?.isDebug != true }
    var onRemoved: ((URL, String, String) -> Void)?
    var canRetryFailed: () -> Bool = { ApplicationSession.current?.isDebug != true }
    var canExecuteRemoval: () -> Bool = { true }
    var onRemovalExecutionChanged: ((Bool) -> Void)?
    private var removalExecuting = false {
        didSet { if removalExecuting != oldValue { onRemovalExecutionChanged?(removalExecuting) } }
    }
    private var removeButton = NSButton()
    private let selectionHint = NSTextField(wrappingLabelWithString: "")
    private var removalBusy = false
    private var removalAlert: NSAlert?
    private var removalAlertIsForced = false
    private var removalQuery = historyRemovalOutput
    private var removalFixture = false
    private var forceRemovalRuns: Set<HistoryRunSelection> = []
    private var entries: [HistoryEntry] = []
    private var displayed: [HistoryEntry] = []
    private let groupRepeated = NSButton(checkboxWithTitle: "", target: nil, action: nil)
    private var groups: [String: [HistoryEntry]] = [:]
    private var matchedRunCount = 0
    private var directory: URL
    private let preferences: UserDefaults
    private var privacyEnabled: Bool { DisplayPrivacy.enabled(in: preferences) }
    private var generation = UUID()
    private var loadingDirectory: URL?
    private var pendingRefreshDirectory: URL?
    private var historyQuery = HistoryStore.loadForDisplay
    private var outputGeneration = UUID()
    private var exportGeneration = UUID()
    private var exportBusy = false
    private var loadIssues: [String] = []
    private var limited = false
    private var initialDividerConfigured = false
    private var selectionInitialized = false

    init(directory: URL, preferences: UserDefaults = ApplicationSession.activePreferences) {
        self.directory = directory
        self.preferences = preferences
        outputGeneration = UUID()
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1040, height: 620),
                              styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
        super.init(window: window)
        window.minSize = NSSize(width: 780, height: 440)
        window.isReleasedWhenClosed = false
        window.delegate = self
        if ApplicationSession.current?.isDebug != true { window.setFrameAutosaveName("MFBProcessingHistory") }
        buildInterface()
        NotificationCenter.default.addObserver(self, selector: #selector(displayPrivacyChanged),
            name: DisplayPrivacy.changed, object: preferences)
    }

    @objc private func displayPrivacyChanged() {
        clearCleanupDetails()
        let selection = Set(selectedRows.map(\.id))
        if let sheet = removalAlert?.window, sheet.sheetParent != nil { sheet.sheetParent?.endSheet(sheet, returnCode: .alertSecondButtonReturn) }
        if exportBusy {
            exportGeneration = UUID()
            exportBusy = false
            refreshButton.isEnabled = true
            progress.stopAnimation(nil)
        }
        if privacyEnabled, detailMode.selectedSegment == 4 { detailMode.selectedSegment = 0 }
        table.reloadData()
        table.selectRowIndexes(IndexSet(displayed.indices.filter { selection.contains(displayed[$0].id) }), byExtendingSelection: false)
        copyButton.toolTip = localized(privacyEnabled ? "privacy.display.copy_visible" : "history.copy_sources")
        copyButton.title = copyButton.toolTip ?? ""
        copyButton.setAccessibilityLabel(copyButton.toolTip)
        detailModeChanged()
    }

    required init?(coder: NSCoder) { nil }

    func show() {
        updateLocalization()
        if !isBackgroundSelfTest, let window {
            let opening = !window.isVisible
            showWindow(nil)
            window.makeKeyAndOrderFront(nil)
            if opening { window.makeFirstResponder(search) }
        }
        configureInitialDivider()
    }

    private func configureInitialDivider() {
        window?.contentView?.layoutSubtreeIfNeeded()
        guard !initialDividerConfigured, split.bounds.width > 0 else { return }
        split.setPosition(split.bounds.width * 0.57, ofDividerAt: 0)
        split.layoutSubtreeIfNeeded()
        table.sizeToFit()
        initialDividerConfigured = true
    }

    func refresh(directory: URL) {
        guard !removalBusy else { return }
        if let loadingDirectory {
            pendingRefreshDirectory = directory == loadingDirectory ? nil : directory
            return
        }
        loadingDirectory = directory
        exportGeneration = UUID()
        exportBusy = false
        resetOutput()
        self.directory = directory
        let token = UUID()
        generation = token
        status.stringValue = localized("history.loading")
        progress.startAnimation(nil)
        refreshButton.isEnabled = false
        updateActions()
        let source = directory
        let query = historyQuery
        DispatchQueue.global(qos: .utility).async { [weak self] in
            let result = Swift.Result {
                try query(source) {
                    DispatchQueue.main.async { [weak self] in
                        guard let self, self.generation == token else { return }
                        self.status.stringValue = localized("history.preparing_read")
                    }
                    try prepareHistoryReadOnlyAccess(directory: source)
                }
            }
            DispatchQueue.main.async {
                guard let self else { return }
                self.loadingDirectory = nil
                if let pending = self.pendingRefreshDirectory {
                    self.pendingRefreshDirectory = nil
                    self.refresh(directory: pending)
                    return
                }
                guard self.generation == token else { return }
                self.progress.stopAnimation(nil)
                self.refreshButton.isEnabled = true
                switch result {
                case let .success(result):
                    self.entries = result.entries
                    self.loadIssues = result.issues
                    self.limited = result.limited
                    self.applyFilter()
                case let .failure(error):
                    self.entries = []
                    self.displayed = []
                    self.loadIssues = [error.localizedDescription]
                    self.table.deselectAll(nil)
                    self.table.reloadData()
                    self.status.stringValue = error.localizedDescription
                    self.detail.string = error.localizedDescription
                    self.updateActions()
                }
            }
        }
    }

    private func buildInterface() {
        guard let content = window?.contentView else { return }
        let root = NSStackView()
        root.orientation = .vertical
        root.alignment = .leading
        root.spacing = HistoryLayout.spacing
        root.translatesAutoresizingMaskIntoConstraints = false
        content.addSubview(root)
        NSLayoutConstraint.activate([
            root.leadingAnchor.constraint(equalTo: content.leadingAnchor, constant: HistoryLayout.margin),
            root.trailingAnchor.constraint(equalTo: content.trailingAnchor, constant: -HistoryLayout.margin),
            root.topAnchor.constraint(equalTo: content.topAnchor, constant: HistoryLayout.margin),
            root.bottomAnchor.constraint(equalTo: content.bottomAnchor, constant: -HistoryLayout.margin)
        ])
        search.delegate = self
        search.sendsSearchStringImmediately = true
        window?.initialFirstResponder = search
        search.setContentHuggingPriority(.defaultLow, for: .horizontal)
        filter.selectedSegment = 0
        filter.target = self
        filter.action = #selector(filterChanged)
        filter.setWidth(96, forSegment: 0)
        filter.setWidth(140, forSegment: 1)
        refreshButton = iconButton("arrow.clockwise", key: "history.refresh", action: #selector(refreshRequested))
        groupRepeated.state = .on
        groupRepeated.target = self
        groupRepeated.action = #selector(groupRepeatedChanged)
        let toolbar = NSStackView(views: [search, filter, groupRepeated, refreshButton])
        toolbar.spacing = HistoryLayout.spacing
        toolbar.orientation = .horizontal
        root.addArrangedSubview(toolbar)
        toolbar.widthAnchor.constraint(equalTo: root.widthAnchor).isActive = true
        search.widthAnchor.constraint(greaterThanOrEqualToConstant: 160).isActive = true

        table.delegate = self
        table.dataSource = self
        table.rowHeight = HistoryLayout.rowHeight
        table.usesAlternatingRowBackgroundColors = false
        table.style = .inset
        table.allowsMultipleSelection = true
        table.allowsEmptySelection = true
        table.columnAutoresizingStyle = .uniformColumnAutoresizingStyle
        for (identifier, width) in [("time", CGFloat(120)), ("source", CGFloat(130)), ("status", CGFloat(115)),
                                    ("verification", CGFloat(110)), ("succeeded", CGFloat(65))] {
            let column = NSTableColumn(identifier: NSUserInterfaceItemIdentifier(identifier))
            column.width = width
            column.minWidth = identifier == "succeeded" ? 55 : 80
            column.maxWidth = identifier == "succeeded" ? 110 : 360
            table.addTableColumn(column)
        }
        let listScroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 574, height: 540))
        listScroll.hasVerticalScroller = true
        listScroll.hasHorizontalScroller = true
        listScroll.autohidesScrollers = true
        listScroll.documentView = table
        listScroll.translatesAutoresizingMaskIntoConstraints = false
        let listContainer = NSView(frame: listScroll.frame)
        listContainer.addSubview(listScroll)
        emptyState.orientation = .vertical
        emptyState.alignment = .centerX
        emptyState.spacing = HistoryLayout.spacing
        emptyState.translatesAutoresizingMaskIntoConstraints = false
        let emptyIcon = NSImageView(image: NSImage(systemSymbolName: "clock.arrow.circlepath", accessibilityDescription: nil) ?? NSImage())
        emptyIcon.symbolConfiguration = NSImage.SymbolConfiguration(pointSize: 28, weight: .regular)
        emptyIcon.contentTintColor = .secondaryLabelColor
        emptyTitle.font = .systemFont(ofSize: NSFont.systemFontSize, weight: .semibold)
        emptyHint.font = HistoryLayout.bodyFont
        emptyHint.textColor = .secondaryLabelColor
        for label in [emptyTitle, emptyHint] { label.alignment = .center }
        for view in [emptyIcon, emptyTitle, emptyHint] { emptyState.addArrangedSubview(view) }
        listContainer.addSubview(emptyState)
        let emptyWidth = emptyState.widthAnchor.constraint(equalToConstant: 300)
        emptyWidth.priority = .defaultHigh
        NSLayoutConstraint.activate([
            listScroll.leadingAnchor.constraint(equalTo: listContainer.leadingAnchor),
            listScroll.trailingAnchor.constraint(equalTo: listContainer.trailingAnchor),
            listScroll.topAnchor.constraint(equalTo: listContainer.topAnchor),
            listScroll.bottomAnchor.constraint(equalTo: listContainer.bottomAnchor),
            emptyState.centerXAnchor.constraint(equalTo: listContainer.centerXAnchor),
            emptyState.centerYAnchor.constraint(equalTo: listContainer.centerYAnchor),
            emptyWidth,
            emptyState.widthAnchor.constraint(lessThanOrEqualTo: listContainer.widthAnchor, constant: -40)
        ])
        detail.isEditable = false
        detail.isSelectable = true
        detail.isRichText = false
        detail.font = HistoryLayout.detailFont
        detail.textContainerInset = NSSize(width: HistoryLayout.spacing, height: HistoryLayout.spacing)
        detail.backgroundColor = .textBackgroundColor
        detail.autoresizingMask = [.width]
        detail.isHorizontallyResizable = false
        detail.isVerticallyResizable = true
        detail.textContainer?.widthTracksTextView = true
        detail.minSize = NSSize(width: 0, height: 0)
        detail.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
        detailScroll = NSScrollView(frame: NSRect(x: 575, y: 0, width: 433, height: 540))
        detailScroll.hasVerticalScroller = true
        detailScroll.autohidesScrollers = true
        detailScroll.documentView = detail
        detailScroll.translatesAutoresizingMaskIntoConstraints = false
        _ = splitController.view
        split.isVertical = true
        split.dividerStyle = .thin
        let listController = NSViewController()
        listController.view = listContainer
        let listItem = NSSplitViewItem(viewController: listController)
        listItem.minimumThickness = 430
        listItem.preferredThicknessFraction = 0.57
        listItem.holdingPriority = .defaultLow
        let detailController = NSViewController()
        detailMode.selectedSegment = 0
        detailMode.controlSize = .small
        detailMode.font = HistoryLayout.smallFont
        detailMode.target = self
        detailMode.action = #selector(detailModeChanged)
        outputFilter.selectedSegment = 0
        outputFilter.target = self
        outputFilter.action = #selector(outputFilterChanged)
        olderButton = iconButton("chevron.left", key: "history.output.older", action: #selector(olderOutput))
        newerButton = iconButton("chevron.right", key: "history.output.newer", action: #selector(newerOutput))
        outputFilter.controlSize = .small
        outputFilter.font = HistoryLayout.smallFont
        outputNavigation = NSStackView(views: [outputFilter, olderButton, newerButton])
        outputNavigation.spacing = 4
        configureFailedFiles()
        let detailRoot = NSStackView(views: [detailMode, outputNavigation, detailScroll, failedContent, ignoredView])
        detailRoot.orientation = .vertical
        detailRoot.alignment = .leading
        detailRoot.spacing = 6
        detailRoot.translatesAutoresizingMaskIntoConstraints = false
        detailScroll.setContentHuggingPriority(.defaultLow, for: .vertical)
        detailScroll.widthAnchor.constraint(equalTo: detailRoot.widthAnchor).isActive = true
        failedContent.widthAnchor.constraint(equalTo: detailRoot.widthAnchor).isActive = true
        ignoredView.widthAnchor.constraint(equalTo: detailRoot.widthAnchor).isActive = true
        // Keep toolbar intrinsic widths out of the split item's sizing negotiation.
        let detailContainer = NSView(frame: NSRect(x: 0, y: 0, width: 433, height: 540))
        detailContainer.addSubview(detailRoot)
        NSLayoutConstraint.activate([
            detailRoot.leadingAnchor.constraint(equalTo: detailContainer.leadingAnchor),
            detailRoot.trailingAnchor.constraint(equalTo: detailContainer.trailingAnchor),
            detailRoot.topAnchor.constraint(equalTo: detailContainer.topAnchor),
            detailRoot.bottomAnchor.constraint(equalTo: detailContainer.bottomAnchor)
        ])
        detailController.view = detailContainer
        let detailItem = NSSplitViewItem(viewController: detailController)
        detailItem.minimumThickness = 280
        detailItem.preferredThicknessFraction = 0.43
        detailItem.holdingPriority = .defaultHigh
        splitController.addSplitViewItem(listItem)
        splitController.addSplitViewItem(detailItem)
        root.addArrangedSubview(split)
        split.widthAnchor.constraint(equalTo: root.widthAnchor).isActive = true
        split.heightAnchor.constraint(greaterThanOrEqualToConstant: 230).isActive = true

        logButton = iconButton("doc.text", key: "history.open_log", action: #selector(openLog), showsTitle: true)
        revealButton = iconButton("folder", key: "history.reveal", action: #selector(revealAudit), showsTitle: true)
        copyButton = iconButton("doc.on.doc", key: "history.copy_sources", action: #selector(copySources), showsTitle: true)
        exportButton = iconButton("arrow.up.doc", key: "history.export.title", action: #selector(exportSelectedRun), showsTitle: true)
        cleanupButton = iconButton("tray.full", key: "cleanup.inspect", action: #selector(openCleanupDetails), showsTitle: true)
        retryFailedButton = iconButton("arrow.clockwise", key: "retry.history.action", action: #selector(retrySelectedFailures), showsTitle: true)
        removeButton = iconButton("trash", key: "history.remove.title", action: #selector(removeSelectedHistory), showsTitle: true)
        removeButton.hasDestructiveAction = true
        let divider = NSBox()
        divider.boxType = .separator
        root.addArrangedSubview(divider)
        divider.widthAnchor.constraint(equalTo: root.widthAnchor).isActive = true
        selectionHint.font = HistoryLayout.smallFont
        selectionHint.textColor = .secondaryLabelColor
        selectionHint.maximumNumberOfLines = 2
        selectionHint.isHidden = true
        root.addArrangedSubview(selectionHint)
        selectionHint.widthAnchor.constraint(equalTo: root.widthAnchor).isActive = true
        let utilitySpacer = NSView()
        let removalSpacer = NSView()
        for spacer in [utilitySpacer, removalSpacer] {
            spacer.setContentHuggingPriority(.fittingSizeCompression, for: .horizontal)
        }
        for views: [NSView] in [[logButton, revealButton, copyButton, exportButton, utilitySpacer],
                               [cleanupButton, retryFailedButton, removalSpacer, removeButton]] {
            let actions = NSStackView(views: views)
            actions.orientation = .horizontal
            actions.distribution = .fill
            actions.spacing = HistoryLayout.spacing
            root.addArrangedSubview(actions)
            actions.widthAnchor.constraint(equalTo: root.widthAnchor).isActive = true
        }
        progress.style = .spinning
        progress.controlSize = .small
        progress.isDisplayedWhenStopped = false
        status.font = HistoryLayout.smallFont
        status.textColor = .secondaryLabelColor
        status.maximumNumberOfLines = 2
        status.lineBreakMode = .byWordWrapping
        status.cell?.truncatesLastVisibleLine = true
        status.setContentHuggingPriority(.defaultLow, for: .horizontal)
        status.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        let footer = NSStackView(views: [progress, status])
        footer.orientation = .horizontal
        footer.alignment = .top
        footer.spacing = HistoryLayout.spacing
        root.addArrangedSubview(footer)
        footer.widthAnchor.constraint(equalTo: root.widthAnchor).isActive = true
        updateLocalization()
        updateActions()
        window?.center()
    }

    private func configureFailedFiles() {
        failedTable.delegate = self
        failedTable.dataSource = self
        failedTable.target = self
        failedTable.doubleAction = #selector(openFailureDetails)
        failedTable.rowHeight = HistoryLayout.rowHeight
        failedTable.usesAlternatingRowBackgroundColors = true
        failedTable.style = .inset
        failedTable.allowsEmptySelection = true
        let path = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("failedPath"))
        path.minWidth = 100
        path.width = 180
        failedTable.addTableColumn(path)
        let reason = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("failedReason"))
        reason.minWidth = 130
        reason.width = 230
        failedTable.addTableColumn(reason)
        failedTable.columnAutoresizingStyle = .lastColumnOnlyAutoresizingStyle
        let scroll = NSScrollView()
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        scroll.documentView = failedTable
        scroll.setContentHuggingPriority(.defaultLow, for: .vertical)
        failedSearch.delegate = self
        failedSearch.sendsSearchStringImmediately = true
        failedSearch.setContentHuggingPriority(.defaultLow, for: .horizontal)
        failedCopyButton = iconButton("doc.on.doc", key: "history.failed_files.copy", action: #selector(copyFailedPath))
        failedRevealButton = iconButton("folder", key: "history.failed_files.reveal", action: #selector(revealFailedPath))
        failedDetailsButton = iconButton("info.circle", key: "history.file_failure.detail", action: #selector(openFailureDetails))
        let toolbar = NSStackView(views: [failedSearch, failedDetailsButton, failedCopyButton, failedRevealButton])
        toolbar.spacing = 4
        failedStatus.font = HistoryLayout.smallFont
        failedStatus.textColor = .secondaryLabelColor
        failedContent.orientation = .vertical
        failedContent.alignment = .leading
        failedContent.spacing = 6
        for view in [toolbar, failedStatus, scroll] as [NSView] {
            failedContent.addArrangedSubview(view)
            view.widthAnchor.constraint(equalTo: failedContent.widthAnchor).isActive = true
        }
    }

    private func iconButton(_ symbol: String, key: String, action: Selector, showsTitle: Bool = false) -> NSButton {
        let button = NSButton(image: NSImage(systemSymbolName: symbol, accessibilityDescription: localized(key)) ?? NSImage(),
                              target: self, action: action)
        button.bezelStyle = showsTitle ? .rounded : .texturedRounded
        button.title = showsTitle ? localized(key) : ""
        button.imagePosition = showsTitle ? .imageLeading : .imageOnly
        button.toolTip = localized(key)
        button.setAccessibilityLabel(localized(key))
        if !showsTitle { button.widthAnchor.constraint(equalToConstant: HistoryLayout.buttonSize).isActive = true }
        button.setContentCompressionResistancePriority(.required, for: .horizontal)
        button.heightAnchor.constraint(equalToConstant: HistoryLayout.buttonSize).isActive = true
        return button
    }

    func updateLocalization() {
        window?.title = localized("history.title")
        search.placeholderString = localized("history.search")
        search.setAccessibilityLabel(localized("history.search"))
        filter.setLabel(localized("history.all"), forSegment: 0)
        filter.setLabel(localized("history.attention"), forSegment: 1)
        filter.setAccessibilityLabel(localized("history.filter"))
        table.setAccessibilityLabel(localized("history.title"))
        groupRepeated.title = localized("history.group.toggle")
        groupRepeated.toolTip = localized("history.group.scope")
        groupRepeated.setAccessibilityHelp(groupRepeated.toolTip)
        detail.setAccessibilityLabel(localized("history.details"))
        detailMode.setLabel(localized("history.summary"), forSegment: 0)
        detailMode.setLabel(localized("history.output.title"), forSegment: 1)
        detailMode.setLabel(localized("history.file_issues"), forSegment: 2)
        detailMode.setLabel(localized("history.batch_issues.tab"), forSegment: 3)
        detailMode.setLabel(localized("history.ignored.tab"), forSegment: 4)
        ignoredView.updateLocalization()
        detailMode.setAccessibilityLabel(localized("history.details"))
        failedSearch.placeholderString = localized("history.failed_files.search")
        failedSearch.setAccessibilityLabel(localized("history.failed_files.search"))
        failedTable.setAccessibilityLabel(localized("history.file_issues"))
        failedTable.tableColumns.first?.title = localized("history.failed_files.path")
        failedTable.tableColumns.last?.title = localized("history.failed_files.reason")
        outputFilter.setLabel(localized("history.output.all_page"), forSegment: 0)
        outputFilter.setLabel(localized("history.output.diagnostics_page"), forSegment: 1)
        outputFilter.setAccessibilityLabel(localized("history.output.filter_page"))
        for column in table.tableColumns { column.title = localized("history.column.\(column.identifier.rawValue)") }
        for (button, key) in [(refreshButton, "history.refresh"), (logButton, "history.open_log"),
                              (revealButton, "history.reveal"), (copyButton, "history.copy_sources"),
                              (exportButton, "history.export.title"),
                               (cleanupButton, "cleanup.inspect"),
                               (retryFailedButton, "retry.history.action"),
                               (removeButton, "history.remove.title"),
                               (failedDetailsButton, "history.file_failure.detail"),
                              (failedCopyButton, "history.failed_files.copy"), (failedRevealButton, "history.failed_files.reveal"),
                              (olderButton, "history.output.older"), (newerButton, "history.output.newer")] {
            let label = localized(button === copyButton && privacyEnabled ? "privacy.display.copy_visible" : key)
            button.toolTip = label
            if button.imagePosition != .imageOnly { button.title = label }
            button.setAccessibilityLabel(label)
        }
        if refreshButton.isEnabled { applyFilter() }
    }

    @objc private func refreshRequested() { refresh(directory: directory) }
    @objc private func filterChanged() { applyFilter() }
    func controlTextDidChange(_ notification: Notification) {
        if (notification.object as? NSSearchField) === failedSearch { filterFailedFiles() }
        else { applyFilter() }
    }

    private var selectedRows: [HistoryEntry] {
        table.selectedRowIndexes.compactMap { displayed.indices.contains($0) ? displayed[$0] : nil }
    }
    private var selectedEntries: [HistoryEntry] {
        let rows = selectedRows
        return rows.contains { groups[$0.id] != nil } ? [] : rows
    }
    private var selected: HistoryEntry? {
        let entries = selectedEntries
        return entries.count == 1 ? entries[0] : nil
    }

    @objc private func groupRepeatedChanged() { applyFilter() }

    private func applyFilter() {
        let priorSelection = selectedRows
        let selectedIDs = Set(priorSelection.filter { groups[$0.id] == nil }.map(\.id))
        let selectedGroups = Set(priorSelection.compactMap { groups[$0.id]?.first?.repeatGroup })
        let query = search.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
        let matches = entries.filter {
            (filter.selectedSegment != 1 || $0.needsAttention)
                && (query.isEmpty || $0.searchable.localizedCaseInsensitiveContains(query))
        }
        matchedRunCount = matches.count
        groups = [:]
        if groupRepeated.state == .on {
            let keyed = matches.compactMap { entry in entry.repeatGroup.map { ($0, entry) } }
            for runs in Dictionary(grouping: keyed, by: { $0.0 }).values where runs.count > 1 {
                groups[runs[0].1.id] = runs.map { $0.1 }
            }
            let hiddenIDs = Set(groups.values.flatMap { $0.dropFirst().map(\.id) })
            displayed = matches.filter { !hiddenIDs.contains($0.id) }
        } else { displayed = matches }
        table.reloadData()
        let indexes = IndexSet(displayed.indices.filter { index in
            let row = displayed[index]
            if let group = groups[row.id]?.first?.repeatGroup { return selectedGroups.contains(group) }
            return selectedIDs.contains(row.id)
        })
        if !indexes.isEmpty {
            table.selectRowIndexes(indexes, byExtendingSelection: false)
        } else if !selectionInitialized, !displayed.isEmpty {
            table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        } else { table.deselectAll(nil) }
        if !entries.isEmpty { selectionInitialized = true }
        showSelected()
    }

    private func updateHistoryStatus() {
        status.stringValue = entries.isEmpty ? localized("history.empty")
            : localized("history.shown", displayed.count, entries.count)
        if !groups.isEmpty { status.stringValue = localized("history.group.shown", displayed.count, matchedRunCount) }
        if limited { status.stringValue += " · " + localized("history.limited") }
        if !loadIssues.isEmpty { status.stringValue += " · " + loadIssues.joined(separator: " · ") }
        status.toolTip = DisplayPrivacy.path(directory.path, hidden: privacyEnabled, problem: !loadIssues.isEmpty)
    }

    func numberOfRows(in tableView: NSTableView) -> Int { tableView === failedTable ? failedPaths.count : displayed.count }
    func tableViewSelectionDidChange(_ notification: Notification) {
        if (notification.object as? NSTableView) === failedTable { updateActions() }
        else { showSelected() }
    }
    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        if tableView === failedTable {
            guard failureDisplayRows.indices.contains(row) else { return nil }
            let isReason = tableColumn?.identifier.rawValue == "failedReason"
            let value = isReason ? failureDisplayRows[row].reason : failureDisplayRows[row].path
            let label = NSTextField(labelWithString: value)
            label.font = HistoryLayout.smallFont
            label.lineBreakMode = isReason ? .byTruncatingTail : .byTruncatingMiddle
            label.toolTip = value
            label.setAccessibilityLabel(value)
            let cell = HistoryResultCell()
            cell.textField = label
            cell.addSubview(label)
            label.translatesAutoresizingMaskIntoConstraints = false
            NSLayoutConstraint.activate([
                label.leadingAnchor.constraint(equalTo: cell.leadingAnchor, constant: 4),
                label.trailingAnchor.constraint(equalTo: cell.trailingAnchor, constant: -4),
                label.centerYAnchor.constraint(equalTo: cell.centerYAnchor)
            ])
            return cell
        }
        guard displayed.indices.contains(row), let column = tableColumn else { return nil }
        let entry = displayed[row]
        let label = NSTextField(labelWithString: "")
        var resultColor = NSColor.labelColor
        label.font = HistoryLayout.smallFont
        label.lineBreakMode = .byTruncatingMiddle
        let group = groups[entry.id]
        switch column.identifier.rawValue {
        case "time": label.stringValue = Self.timestampLabel(entry.timestamp)
        case "source":
            if privacyEnabled {
                label.stringValue = localized("privacy.display.hidden")
                label.toolTip = label.stringValue
            } else if let paths = entry.context?.inputs, !paths.isEmpty {
                let first = URL(fileURLWithPath: paths[0]).lastPathComponent
                label.stringValue = paths.count == 1 ? first : localized("history.source_multiple", first, paths.count)
                label.toolTip = paths.joined(separator: "\n")
            } else { label.stringValue = localized("result.unknown") }
        case "status":
            if let group {
                label.stringValue = localized("history.group.count", group.count)
                resultColor = .secondaryLabelColor
                break
            }
            label.stringValue = localized(entry.statusKey)
                + (entry.auxiliaryAttention.isEmpty ? "" : "\n" + entry.auxiliaryAttention)
            label.toolTip = entry.statusLabel
            label.setAccessibilityLabel(entry.statusLabel)
            label.maximumNumberOfLines = 2
            label.lineBreakMode = .byWordWrapping
            resultColor = entry.statusColor
        case "verification":
            label.stringValue = group == nil ? entry.verification?.countStatusForDisplay ?? localized("result.unknown") : "—"
            resultColor = group == nil && entry.hasVerificationFailure ? .systemRed : .secondaryLabelColor
        case "succeeded": label.stringValue = group == nil ? entry.succeededLabel : "—"; label.alignment = .right
        default: return nil
        }
        if label.toolTip == nil { label.toolTip = label.stringValue }
        let cell = HistoryResultCell()
        cell.textField = label
        cell.resultColor = resultColor
        cell.addSubview(label)
        label.translatesAutoresizingMaskIntoConstraints = false
        NSLayoutConstraint.activate([
            label.leadingAnchor.constraint(equalTo: cell.leadingAnchor, constant: 4),
            label.trailingAnchor.constraint(equalTo: cell.trailingAnchor, constant: -4),
            label.centerYAnchor.constraint(equalTo: cell.centerYAnchor)
        ])
        return cell
    }

    private static func timestampLabel(_ value: String) -> String {
        let parser = ISO8601DateFormatter()
        parser.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        var date = parser.date(from: value)
        if date == nil { parser.formatOptions = [.withInternetDateTime]; date = parser.date(from: value) }
        guard let date else { return value }
        let formatter = DateFormatter()
        formatter.dateStyle = .short
        formatter.timeStyle = .short
        return formatter.string(from: date)
    }

    private func showSelected() {
        resetOutput()
        failedSearch.stringValue = ""
        filterFailedFiles()
        updateHistoryStatus()
        let selection = selectedEntries
        detailMode.setLabel(localized(selection.count == 2 ? "history.compare" : "history.summary"), forSegment: 0)
        detailMode.setLabel(localized(selection.count == 2 ? "history.compare.failures" : "history.file_issues"), forSegment: 2)
        let rows = selectedRows
        if rows.count == 1, let group = groups[rows[0].id], let source = rows[0].repeatGroup {
            detail.string = ([localized("history.group.summary", group.count, source.file_count),
                              localized("history.group.inspect"), ""] + group.map {
                Self.timestampLabel($0.timestamp) + " · " + $0.statusLabel
            }).joined(separator: "\n")
        } else if rows.contains(where: { groups[$0.id] != nil }) {
            detail.string = localized("history.group.inspect")
        } else if selection.count == 2 { detail.string = Self.renderComparison(selection, privacy: privacyEnabled) }
        else if selection.count > 2 { detail.string = localized("history.selection.count", selection.count) }
        else { detail.string = selected.map { Self.render($0, privacy: privacyEnabled) } ?? localized(displayed.isEmpty && !entries.isEmpty ? "history.no_match" : "history.select") }
        detail.scrollToBeginningOfDocument(nil)
        updateActions()
    }

    fileprivate static func renderComparison(_ entries: [HistoryEntry], privacy: Bool = false) -> String {
        guard entries.count == 2 else { return localized("history.compare.select_two") }
        if privacy {
            return ([localized("history.compare")] + entries.enumerated().map { index, entry in
                localized("history.compare.batch", index + 1) + "\n" + renderPrivate(entry)
            }).joined(separator: "\n\n")
        }
        var sections = [localized("history.compare")]
        if !entries[0].sizeMeasurementsComparable(to: entries[1]) {
            sections.append(localized("history.compare.not_comparable"))
        }
        let unknown = localized("result.unknown")
        func count(_ value: Int?) -> String { value.map(String.init) ?? unknown }
        func row(_ key: String, _ value: String) -> String { localized("history.detail.\(key)") + ": " + value }
        for (index, entry) in entries.enumerated() {
            var lines = [localized("history.compare.batch", index + 1) + ": " + entry.stamp,
                         localized(entry.statusKey) + " · " + timestampLabel(entry.timestamp),
                         row("mode", entry.modeLabel ?? unknown), row("version", entry.context?.version ?? unknown)]
            for (key, media) in entry.mediaForDisplay {
                let title = localized("history.media.\(key)") + ": "
                if media?.active == false { lines.append(title + localized("history.not_run")); continue }
                lines += [title + localized("result.counts", count(media?.succeeded), count(media?.skipped),
                                             count(media?.failed), count(media?.ignored)),
                          row("exit", count(media?.exit_code)) + " · " + localized("result.unprocessed", count(media?.unprocessed))]
            }
            lines += [row("count_status", entry.verification?.countStatusForDisplay ?? unknown),
                      row("integrity", entry.summary?.integrity.state ?? unknown)
                        + " · " + row("issues", count(entry.summary?.integrity.issue_count))]
            if let verification = entry.verification {
                lines.append(row("verification_state", verification.has_warnings || verification.issue_count > 0 || verification.count_status?.hasPrefix("MISMATCH") == true ? "WARNINGS" : "CLEAN")
                    + " · " + row("issues", String(verification.issue_count)))
            } else { lines.append(row("verification_state", unknown)) }
            if entry.isRestoreJpeg {
                lines.append(entry.sizeOutcome)
                if entry.summary?.sizeInvalid == true { lines.append(localized("history.space.invalid")) }
            } else if let size = entry.summary?.size {
                lines += [entry.sizeOutcome,
                          row("input_bytes", size.input_bytes.map(HistoryEntry.sizeLabel) ?? unknown),
                          row("output_bytes", size.output_bytes.map(HistoryEntry.sizeLabel) ?? unknown), localized(size.scopeKey)]
            } else { lines.append(localized(entry.summary?.sizeInvalid == true ? "history.space.invalid" : "history.space.not_recorded")) }
            let sources = entry.context?.inputs ?? []
            lines += [row("sources", sources.isEmpty ? unknown : sources.joined(separator: "\n")),
                      row("output", entry.outputPaths ?? unknown)]
            for version in Set(entry.configSnapshots.map { $0.pipeline + ": " + $0.packageVersion }).sorted() {
                lines.append(row("config_package_version", version))
            }
            if let error = entry.finished?.error { lines.append(row("error", error)) }
            if !entry.issues.isEmpty { lines += entry.issues }
            sections.append(lines.joined(separator: "\n"))
        }
        sections.append(renderConfigurationComparison(entries))
        return sections.joined(separator: "\n\n")
    }

    private static func renderConfigurationComparison(_ entries: [HistoryEntry]) -> String {
        var lines = [localized("history.compare.config")]
        let pipelines = ["img", "vid"].filter { pipeline in
            entries.contains { entry in
                entry.configSnapshots.contains { $0.pipeline == pipeline }
                    || (entry.context?.fastVideo == true ? pipeline == "img" && entry.mediaForDisplay.contains { $0.1?.active == true }
                        : (pipeline == "img" ? entry.summary?.img.active : entry.summary?.vid.active) == true)
            }
        }
        if pipelines.isEmpty { return (lines + [localized("history.config.not_recorded")]).joined(separator: "\n") }
        let missing = localized("history.compare.config.missing")
        for pipeline in pipelines {
            let snapshots = entries.map { $0.configSnapshots.filter { $0.pipeline == pipeline } }
            lines += ["", localized("history.media.\(pipeline)")]
            guard entries.allSatisfy({ !$0.configEvidenceInvalid && $0.issues.isEmpty }),
                  snapshots.allSatisfy({ $0.count == 1 }),
                  let left = try? snapshots[0][0].comparisonFields(),
                  let right = try? snapshots[1][0].comparisonFields()
            else {
                lines += [localized("history.compare.config.unavailable"),
                          localized("history.compare.config.snapshots", snapshots[0].count, snapshots[1].count)]
                continue
            }
            for (key, first, second) in [("values", left.values, right.values), ("sources", left.sources, right.sources)] {
                let changed = Set(first.keys).union(second.keys).filter { first[$0] != second[$0] }.sorted()
                if changed.isEmpty {
                    lines.append(localized("history.compare.config.\(key).same"))
                } else {
                    lines.append(localized("history.compare.config.\(key)"))
                    for field in changed {
                        lines.append("  " + localized("history.compare.config.field", field, first[field] ?? missing, second[field] ?? missing))
                    }
                }
            }
        }
        return lines.joined(separator: "\n")
    }

    private static func storageFailureDetails(_ entry: HistoryEntry, privacy: Bool) -> [String] {
        guard let receipt = entry.interruptedStorageDelivery, let error = receipt.finalizationError else { return [] }
        let diskFull = "database or disk is full"
        let full = error == diskFull || error.hasSuffix(": Error code 13: " + diskFull)
        var lines = ["", localized(full ? "result.delivery_storage_full" : "result.delivery_storage_failed"),
                     localized("result.independent_delivery_facts", String(receipt.encoded),
                               String(receipt.photosVerified), receipt.sourceRetained.map(String.init) ?? localized("result.unknown"))]
        if !privacy { lines.append(error) }
        return lines
    }

    private static func renderPrivate(_ entry: HistoryEntry) -> String {
        if entry.hasValidRetryReuse || entry.hasValidRetryFinalization, let reference = entry.retryOutcomeReference {
            let prefix = entry.hasValidRetryFinalization ? "retry.finalized" : "retry.reused"
            return [entry.statusLabel, timestampLabel(entry.timestamp), localized("privacy.display.scope"),
                localized(prefix + ".info"), localized(prefix + ".counts"), reference.detail(privacy: true)].joined(separator: "\n\n")
        }
        let unknown = localized("result.unknown")
        func count(_ value: Int?) -> String { value.map(String.init) ?? unknown }
        func row(_ key: String, _ value: String) -> String { localized("history.detail.\(key)") + ": " + value }
        var lines = [entry.statusLabel, timestampLabel(entry.timestamp), localized("privacy.display.scope"), "",
            row("mode", entry.modeLabel ?? unknown), entry.sizeOutcome]
        if let reference = entry.failedRetryRequest { lines += [reference.detail(privacy: true)] }
        for (key, media) in entry.mediaForDisplay {
            lines.append(localized("history.media.\(key)"))
            if media?.active == false { lines.append(localized("history.not_run")); continue }
            lines += [localized("result.counts", count(media?.succeeded), count(media?.skipped),
                count(media?.failed), count(media?.ignored)), localized("result.unprocessed", count(media?.unprocessed)),
                row("exit", count(media?.exit_code))]
        }
        lines += [row("sources", localized("privacy.display.hidden")), row("output", localized("privacy.display.hidden")),
            row("integrity", entry.summary?.integrity.state ?? unknown), row("issues", count(entry.summary?.integrity.issue_count))]
        for verification in entry.inputVerifications.isEmpty ? [entry.verification].compactMap({ $0 }) : Array(entry.inputVerifications.values) {
            lines += [row("source_inventory", String(verification.source_count)),
                row("optimized_inventory", String(verification.optimized_count)), row("failed_inventory", String(verification.failed_count)),
                row("remaining_inventory", String(verification.source_remaining_count)), row("deleted_inventory", String(verification.verified_deleted_count))]
            if verification.has_warnings || verification.issue_count > 0 || verification.count_status?.hasPrefix("MISMATCH") == true {
                lines += [row("verified_source", verification.source_path ?? unknown), row("count_status", verification.countStatusForDisplay ?? unknown)]
            }
        }
        func numericFields(_ object: [String: Any], prefix: String = "") -> [String] {
            object.keys.sorted().flatMap { key -> [String] in
                let field = prefix.isEmpty ? key : prefix + "." + key
                if let nested = object[key] as? [String: Any] { return numericFields(nested, prefix: field) }
                if let value = object[key] as? NSNumber {
                    return [field + ": " + (CFGetTypeID(value) == CFBooleanGetTypeID() ? (value.boolValue ? "true" : "false") : value.stringValue)]
                }
                return []
            }
        }
        for snapshot in entry.configSnapshots {
            lines += ["", localized("history.effective_config"), row("config_pipeline", snapshot.pipeline)]
            if let object = try? JSONSerialization.jsonObject(with: Data(snapshot.values.utf8)) as? [String: Any] {
                lines += numericFields(object)
            } else { lines.append(localized("history.config.invalid")) }
        }
        if let reason = entry.independentVerificationUnavailable { lines += ["", reason.label] }
        if let error = entry.finished?.error { lines += ["", row("error", error)] }
        lines += entry.issues
        if let summary = entry.summary, !summary.failed_files.isEmpty { lines += ["", localized("history.failed_files")] + summary.failed_files }
        lines += storageFailureDetails(entry, privacy: true)
        if entry.hasMixedDeliveryFacts, let text = entry.fastDeliveries.first?.workingCopyRetentionText { lines += ["", text] }
        for receipt in entry.outputCleanups where receipt.needsAttention { lines += ["", receipt.detailText(privacy: true)] }
        if entry.historicalOutputCleanupInvalid { lines += ["", localized("cleanup.historical.invalid")] }
        else if let historical = entry.historicalOutputCleanup, historical.needsAttention { lines += ["", historical.detail(privacy: true)] }
        for receipt in entry.fastDeliveries where receipt.isDeferred { lines += ["", receipt.deferredDetails] }
        for invocation in entry.invocations {
            if let error = invocation.binary.diagnostic { lines += ["", row("worker_observation_error", error)] }
        }
        for storage in entry.outputStorage.values where storage.state == "failed" || !storage.capture_complete {
            lines += ["", storage.detailText]
        }
        return lines.joined(separator: "\n")
    }

    fileprivate static func render(_ entry: HistoryEntry, privacy: Bool = false) -> String {
        if privacy { return renderPrivate(entry) }
        let unknown = localized("result.unknown")
        func count(_ value: Int?) -> String { value.map(String.init) ?? unknown }
        func row(_ key: String, _ value: String) -> String { localized("history.detail.\(key)") + ": " + value }
        func verificationRows(_ verification: HistoryVerification) -> [String] {
            [row("verification_state", verification.has_warnings || verification.issue_count > 0 || verification.count_status?.hasPrefix("MISMATCH") == true ? "WARNINGS" : "CLEAN"),
             row("count_status", verification.countStatusForDisplay ?? unknown),
             row("verified_source", verification.source_path ?? unknown),
             row("issues", String(verification.issue_count)),
             row("source_inventory", String(verification.source_count)),
             row(entry.isRestoreJpeg ? "restored_inventory" : "optimized_inventory", String(verification.optimized_count)),
             row("skipped_inventory", String(verification.skipped_count)),
             row("failed_inventory", String(verification.failed_count)),
             row("remaining_inventory", String(verification.source_remaining_count)),
             row("deleted_inventory", String(verification.verified_deleted_count))]
        }
        var lines = [entry.statusLabel, Self.timestampLabel(entry.timestamp), ""]
        if entry.hasValidRetryReuse || entry.hasValidRetryFinalization, let reference = entry.retryOutcomeReference {
            let prefix = entry.hasValidRetryFinalization ? "retry.finalized" : "retry.reused"
            return (lines + [localized(prefix + ".info"), localized(prefix + ".counts"), reference.detail(privacy: false)]).joined(separator: "\n\n")
        }
        if let reference = entry.failedRetryRequest {
            lines += [reference.detail(privacy: false)]
            if entry.hasValidRetryReuse { lines += [localized("retry.reused.info"), localized("retry.reused.counts")] }
        }
        if entry.isRestoreJpeg {
            lines.append(entry.sizeOutcome)
            if entry.summary?.sizeInvalid == true { lines.append(localized("history.space.invalid")) }
        } else if let size = entry.summary?.size {
            lines.append(localized("history.space.title"))
            lines += [entry.sizeOutcome,
                      row("input_bytes", size.input_bytes.map(HistoryEntry.sizeLabel) ?? unknown),
                      row("output_bytes", size.output_bytes.map(HistoryEntry.sizeLabel) ?? unknown),
                      localized(size.scopeKey), localized("history.space.note")]
        } else if entry.summary?.sizeInvalid == true {
            lines.append(localized("history.space.title"))
            lines.append(localized("history.space.invalid"))
        } else {
            lines.append(localized("history.space.title"))
            lines.append(localized("history.space.not_recorded"))
        }
        lines += ["",
                     row("mode", entry.modeLabel ?? unknown),
                     row("sources", entry.context?.inputs.isEmpty == false ? entry.context!.inputs.joined(separator: "\n") : unknown),
                     row("output", entry.outputPaths ?? unknown),
                     row("backup", entry.context?.backup ?? unknown)]
        if let context = entry.context {
            lines += [row("dry_run", localized(context.dry_run ? "settings.value.true" : "settings.value.false")),
                      row("in_place", localized(context.in_place ? "settings.value.true" : "settings.value.false")),
                      row("shortest_path", localized(context.shortest_path ? "settings.value.true" : "settings.value.false"))]
            lines.append(row("version", context.version ?? unknown))
        lines.append(row("run_id", context.run_id ?? unknown))
            for (key, value) in [("retry", context.retry), ("resume", context.resume), ("no_resume", context.no_resume)] {
                lines.append(row(key, value.map { localized($0 ? "settings.value.true" : "settings.value.false") } ?? unknown))
            }
        }
        lines += ["", localized("history.effective_config")]
        if entry.configSnapshots.isEmpty {
            lines.append(localized(entry.configMarkerSeen ? "history.config.invalid" : "history.config.not_recorded"))
        } else {
            lines.append(row("config_invocations", String(entry.configInvocationCount)))
            for (index, snapshot) in entry.configSnapshots.enumerated() {
                lines += ["", row("config_snapshot", String(index + 1)),
                          row("config_pipeline", snapshot.pipeline),
                          row("config_package_version", snapshot.packageVersion),
                          row("config_values", snapshot.values),
                          row("config_sources", snapshot.sources)]
            }
        }
        lines += ["", localized("history.worker.title"), localized("history.worker.note")]
        if let queue = entry.fileQueueCounts { lines.append(queue.text(scope: entry.fileQueueScope)) }
        lines.append(localized("history.output_storage.note"))
        if entry.unboundOutputStorageInvalid { lines.append(localized("history.output_storage.unbound")) }
        if entry.invocationEvidenceInvalid {
            lines.append(localized("history.worker.invalid"))
        } else if entry.invocations.isEmpty {
            lines.append(localized("history.worker.not_recorded"))
            lines.append(localized("history.output_storage.not_recorded"))
        } else {
            for invocation in entry.invocations {
                lines += ["", row("invocation_id", invocation.invocation_id), row("config_pipeline", invocation.pipeline),
                    row("worker_program", invocation.program_requested), row("worker_path", invocation.program_path ?? unknown)]
                if let evidence = entry.filePlans[invocation.invocation_id]?.img_fidelity { lines.append(evidence.description) }
                let arguments = try? JSONSerialization.data(withJSONObject: invocation.arguments, options: [.prettyPrinted, .sortedKeys])
                lines.append(row("worker_arguments", arguments.map { String(decoding: $0, as: UTF8.self) } ?? unknown))
                if let bytes = invocation.binary.bytes, let hash = invocation.binary.blake3 {
                    lines.append(row("worker_binary", "\(bytes) B · \(hash)"))
                } else { lines.append(row("worker_observation_error", invocation.binary.diagnostic ?? unknown)) }
                lines.append(row("config_package_version", entry.invocationConfigs[invocation.invocation_id]?.packageVersion ?? unknown))
                if entry.workerExecutionEvidenceInvalid {
                    lines.append(localized("history.worker.execution.invalid"))
                } else if let observations = entry.workerExecutions[invocation.invocation_id], let last = observations.last {
                    lines.append(localized("history.worker.execution.pid", String(last.pid)))
                    if last.state == "spawned" { lines.append(localized("history.worker.execution.spawned")) }
                    else if let signal = last.signal { lines.append(localized("history.worker.execution.signal", String(signal))) }
                    else { lines.append(localized("history.worker.execution.exited", last.exit_code.map(String.init) ?? unknown)) }
                } else { lines.append(entry.executionWithoutPIDText(invocation.invocation_id)) }
                lines += [localized("history.output_storage.title"), entry.outputStorageText(for: invocation.invocation_id)]
            }
        }
        lines += ["", localized("history.processor_counts")]
        for (key, media) in entry.mediaForDisplay {
            lines.append(localized("history.media.\(key)"))
            if let media, !media.active { lines.append(localized("history.not_run")); continue }
            lines += ["  " + localized("result.counts", count(media?.succeeded), count(media?.skipped),
                                      count(media?.failed), count(media?.ignored)),
                      "  " + localized("result.unprocessed", count(media?.unprocessed)),
                      "  " + row("exit", count(media?.exit_code))]
        }
        lines += ["", localized("history.verification")]
        if let retained = entry.retainedOnlySourceCount {
            lines.append(localized("result.retained_only_facts", String(retained)))
        } else {
            lines += [row("integrity", entry.summary?.integrity.state ?? unknown),
                      row("issues", count(entry.summary?.integrity.issue_count))]
            if let verification = entry.verification {
                lines += verificationRows(verification)
            } else { lines += [row("verification_state", unknown), row("count_status", unknown)] }
        }
        if let inputPlan = entry.inputPlan {
            for input in inputPlan.inputs {
                lines += ["", row("output", input.output ?? unknown)]
                if let receipt = entry.inputVerifications[input.source] {
                    lines += verificationRows(receipt)
                } else {
                    lines += [row("verified_source", input.source), row("count_status", unknown)]
                }
            }
        }
        if entry.context?.checkpointedMedia == true {
            lines += storageFailureDetails(entry, privacy: false)
            if entry.fastDeliveryInvalid { lines += ["", localized("result.delivery_invalid")] }
            for receipt in entry.fastDeliveries where receipt.isDeferred {
                lines += ["", localized("result.delivery_record_title"), receipt.deferredDetails]
                if let error = receipt.finalizationError { lines.append(error) }
            }
            if !entry.fastDeliveryInvalid {
                let confirmedQuarantine = entry.confirmedPhotosQuarantine
                for receipt in entry.fastDeliveries {
                    if let original = receipt.originalDelivery {
                        lines += ["", localized("result.delivery_record_title"), original.summary]
                    }
                    guard let quarantined = receipt.finalPhotosQuarantineCount else { continue }
                    let locations = confirmedQuarantine == quarantined ? receipt.finalPhotosQuarantineLocationsText : nil
                    lines += ["", localized("result.delivery_record_title"),
                              locations ?? localized("result.final_photos_quarantine", String(quarantined)),
                              localized("result.independent_delivery_facts", String(receipt.encoded),
                                        String(receipt.photosVerified), count(receipt.sourceRetained))]
                    if locations != nil { lines.append(localized("result.final_photos_quarantine_resume")) }
                }
            }
            lines += ["", localized("cleanup.history_title")]
            if let result = entry.recoveryCleanupReceipt { lines.append(result.statusText) }
            else if entry.cleanupRecoveryInvalid { lines.append(localized("cleanup.recovery.unconfirmed")) }
            if entry.outputCleanupInvalid { lines.append(localized("cleanup.invalid")) }
            else if entry.outputCleanups.isEmpty { lines.append(localized("cleanup.not_recorded")) }
            else { lines += entry.outputCleanups.map(\.detailText) }
            if entry.historicalOutputCleanupInvalid { lines.append(localized("cleanup.historical.invalid")) }
            else if let historical = entry.historicalOutputCleanup { lines += ["", historical.detail(privacy: false)] }
        }
        if let reason = entry.independentVerificationUnavailable { lines += ["", reason.label] }
        if let error = entry.finished?.error { lines += ["", row("error", error)] }
        if !entry.issues.isEmpty { lines += ["", localized("history.read_issues")] + entry.issues }
        if entry.legacy { lines += ["", localized("history.legacy_note")] }
        if let summary = entry.summary {
            if !summary.failed_files.isEmpty { lines += ["", localized("history.failed_files")] + summary.failed_files }
            if !summary.skipped_files.isEmpty { lines += ["", localized("history.skipped_files")] + summary.skipped_files }
        }
        lines += ["", row("audit", entry.audit.path)]
        return lines.joined(separator: "\n")
    }

    private func updateActions() {
        let ready = refreshButton.isEnabled && !exportBusy && !removalBusy
        emptyState.isHidden = !ready || !displayed.isEmpty
        emptyTitle.stringValue = localized(!loadIssues.isEmpty ? "history.read_issues" : entries.isEmpty ? "history.empty" : "history.no_match")
        emptyHint.stringValue = localized(!loadIssues.isEmpty ? "history.empty.read_hint" : entries.isEmpty ? "history.empty.hint" : "history.filtered.hint")
        let single = ready && selected != nil
        let pair = ready && selectedEntries.count == 2 && selectedEntries.allSatisfy(\.hasStoredOutput)
        table.isEnabled = ready
        search.isEnabled = ready
        filter.isEnabled = ready
        groupRepeated.isEnabled = ready
        let failuresVisible = single && detailMode.selectedSegment == 2
        let ignoredVisible = single && detailMode.selectedSegment == 4
        failedContent.isHidden = !failuresVisible
        ignoredView.isHidden = !ignoredVisible
        ignoredView.setEnabled(ignoredVisible)
        detailScroll.isHidden = failuresVisible || ignoredVisible
        outputNavigation.isHidden = detailMode.selectedSegment != 1
        failedSearch.isEnabled = failuresVisible
        failedTable.isEnabled = failuresVisible
        failedCopyButton.isEnabled = failuresVisible && selectedFailedPath != nil
        let recordedLocation = failuresVisible ? selectedRecordedFileURL : nil
        failedRevealButton.isEnabled = recordedLocation.map(HistoryStore.regularFile) == true
        let unavailable = recordedLocation != nil && !failedRevealButton.isEnabled
        failedStatus.stringValue = failedStatusBase + (unavailable ? "\n" + localized("history.failed_files.unavailable") : "")
        failedStatus.setAccessibilityLabel(failedStatus.stringValue)
        failedDetailsButton.isEnabled = failuresVisible && failureDisplayRows.indices.contains(failedTable.selectedRow)
            && !failureDisplayRows[failedTable.selectedRow].observations.isEmpty
        logButton.isEnabled = single && !outputLoading && (selected?.hasStoredOutput == true || (!privacyEnabled && selected?.logs.isEmpty == false))
        detailMode.setEnabled(single && selected?.hasStoredOutput == true, forSegment: 1)
        detailMode.setEnabled(single || pair, forSegment: 2)
        detailMode.setEnabled(single && selected?.hasStoredOutput == true, forSegment: 3)
        detailMode.setEnabled(single && !privacyEnabled && selected?.hasStoredOutput == true && selected?.context?.checkpointedMedia == true, forSegment: 4)
        olderButton.isEnabled = single && detailMode.selectedSegment == 1 && !outputLoading && outputPage?.hasOlder == true
        newerButton.isEnabled = single && detailMode.selectedSegment == 1 && !outputLoading && outputPage?.hasNewer == true
        outputFilter.isEnabled = single && detailMode.selectedSegment == 1 && !outputLoading && outputPage != nil
        revealButton.isEnabled = single && !privacyEnabled
        copyButton.isEnabled = ready && (privacyEnabled ? !selectedEntries.isEmpty : selectedEntries.contains { $0.context?.inputs.isEmpty == false })
        copyButton.toolTip = localized(privacyEnabled ? "privacy.display.copy_visible" : "history.copy_sources")
        copyButton.title = copyButton.toolTip ?? ""
        copyButton.setAccessibilityLabel(copyButton.toolTip)
        exportButton.isEnabled = single && !privacyEnabled && !outputLoading && issueScanControl == nil && selected?.hasStoredOutput == true
        exportButton.toolTip = privacyEnabled ? localized("privacy.display.raw_disabled") : localized("history.export.scope")
        cleanupButton.isEnabled = single && selected?.context?.checkpointedMedia == true && (!privacyEnabled || selected?.hasCleanupAttention == true)
        retryFailedButton.isEnabled = single && canRetryFailed() && onRetryFailed != nil && selected?.failedRetrySelection != nil
        retryFailedButton.isHidden = ApplicationSession.current?.isDebug == true || onRetryFailed == nil
        let selection = selectedEntries
        let count = selection.count
        let request = removalRequest(for: selection)
        let forced = request?.isForced == true
        let readOnly = ApplicationSession.current?.isDebug == true && !removalFixture
        removeButton.isEnabled = ready && !readOnly && request != nil
        removeButton.title = forced ? localized("history.force.title")
            : count > 1 ? localized("history.remove.selected_count", count) : localized("history.remove.title")
        removeButton.setAccessibilityLabel(removeButton.title)
        let problem: String?
        if count > HistoryRemovalRequest.maximumRuns {
            problem = localized("history.selection.limit", HistoryRemovalRequest.maximumRuns)
        } else if forced {
            problem = localized("history.force.selection")
        } else if count > 0 && request == nil {
            problem = localized("history.selection.unsupported")
        } else { problem = nil }
        selectionHint.isHidden = readOnly || (count < 2 && problem == nil)
        selectionHint.stringValue = [localized("history.selection.count", count), problem].compactMap { $0 }.joined(separator: " · ")
        selectionHint.toolTip = selectionHint.stringValue
        removeButton.toolTip = readOnly ? localized("debug.preview_only") : problem ?? removeButton.title
    }

    @objc private func retrySelectedFailures() {
        guard retryFailedButton.isEnabled, canRetryFailed(), ApplicationSession.current?.isDebug != true,
              let selection = selected?.failedRetrySelection, let onRetryFailed, let window else { return }
        let alert = NSAlert()
        alert.messageText = localized("retry.history.title")
        alert.informativeText = localized("retry.history.info") + "\n\n"
            + localized("retry.parent", DisplayPrivacy.path(selection.parentWorkingCopy, hidden: privacyEnabled))
        alert.addButton(withTitle: localized("retry.only_failed"))
        alert.addButton(withTitle: localized("alert.cancel"))
        alert.beginSheetModal(for: window) { [weak self] response in
            guard response == .alertFirstButtonReturn, let self, self.canRetryFailed(),
                  ApplicationSession.current?.isDebug != true else { return }
            onRetryFailed(selection)
        }
    }

    func windowWillClose(_ notification: Notification) {
        pendingRefreshDirectory = nil
        clearCleanupDetails()
        clearFailureDetails()
        cancelIssueScan()
        exportGeneration = UUID()
        if exportBusy { finishExport(localized("history.export.cancelled")) }
    }

    private func finishExport(_ message: String) {
        exportBusy = false
        refreshButton.isEnabled = true
        progress.stopAnimation(nil)
        status.stringValue = message
        updateActions()
    }

    private func removalRequest(for selection: [HistoryEntry]) -> HistoryRemovalRequest? {
        if let normal = try? HistoryRemovalRequest(entries: selection, directory: directory),
           let runs = normal.runs, Set(runs) != forceRemovalRuns {
            return normal
        }
        return try? HistoryRemovalRequest(entries: selection, directory: directory, force: true)
    }

    @objc private func removeSelectedHistory() {
        let selection = selectedEntries
        guard removeButton.isEnabled, let window, window.isVisible, window.attachedSheet == nil,
              let request = removalRequest(for: selection) else { return }
        let source = directory
        let query = removalQuery
        removalBusy = true
        refreshButton.isEnabled = false
        status.stringValue = localized("history.remove.loading")
        progress.startAnimation(nil)
        updateActions()
        DispatchQueue.global(qos: .utility).async { [weak self] in
            let result = Swift.Result { try HistoryRemovalPreview.decode(query(request, source), request: request, directory: source) }
            DispatchQueue.main.async {
                guard let self else { return }
                do {
                    let preview = try result.get()
                    guard self.window?.isVisible == true, window.attachedSheet == nil else { self.finishRemoval(localized("history.remove.cancelled")); return }
                    self.progress.stopAnimation(nil)
                    let alert = NSAlert()
                    alert.messageText = localized(request.isForced ? "history.force.preview" : "history.remove.preview")
                    let privacy = self.privacyEnabled
                    let selectedBatches = selection.map { entry in
                        let name = privacy ? localized("privacy.display.hidden")
                            : entry.context?.inputs.first.map { URL(fileURLWithPath: $0).lastPathComponent } ?? localized("result.unknown")
                        return "• " + Self.timestampLabel(entry.timestamp) + " · " + name
                    }
                    Self.setRemovalDetails(preview.detail(privacy: privacy, selectedBatches: selectedBatches), on: alert)
                    alert.alertStyle = .warning
                    alert.addButton(withTitle: localized(request.isForced ? "history.force.confirm" : "history.remove.confirm"))
                    alert.addButton(withTitle: localized("history.remove.cancel"))
                    alert.buttons.first?.hasDestructiveAction = true
                    if request.isForced {
                        alert.buttons.first?.keyEquivalent = ""
                        alert.buttons.last?.keyEquivalent = "\r"
                    }
                    self.removalAlertIsForced = request.isForced
                    self.removalAlert = alert
                    self.refreshRemovalAvailability()
                    alert.beginSheetModal(for: window) { [weak self] response in
                        guard let self else { return }
                        self.removalAlert = nil
                        guard response == .alertFirstButtonReturn, window.isVisible else {
                            self.finishRemoval(localized("history.remove.cancelled")); return
                        }
                        var approved = request
                        approved.snapshot_token = preview.snapshot_token
                        self.executeRemoval(approved, preview: preview, source: source)
                    }
                } catch {
                    if error is HistoryRemovalEvidenceError, let runs = request.runs {
                        self.forceRemovalRuns = Set(runs)
                        self.finishRemoval(localized("history.force.selection"))
                    } else {
                        self.finishRemoval(error.localizedDescription)
                    }
                }
            }
        }
    }

    func refreshRemovalAvailability() {
        guard let alert = removalAlert else { return }
        let allowed = canExecuteRemoval()
        alert.buttons.first?.isEnabled = allowed
        alert.informativeText = localized(removalAlertIsForced ? "history.force.scope" : "history.remove.scope") + "\n\n"
            + localized(allowed ? "history.remove.blocks_media" : "history.remove.media_busy")
    }

    private func finishRemoval(_ message: String) {
        removalExecuting = false
        removalBusy = false
        refreshButton.isEnabled = true
        progress.stopAnimation(nil)
        status.stringValue = message
        updateActions()
    }

    private static func setRemovalDetails(_ text: String, on alert: NSAlert) {
        let view = NSTextView(frame: NSRect(x: 0, y: 0, width: 560, height: 280))
        view.string = text
        view.isEditable = false
        view.isSelectable = true
        view.isHorizontallyResizable = false
        view.isVerticallyResizable = true
        view.minSize = .zero
        view.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
        view.autoresizingMask = [.width]
        view.textContainer?.widthTracksTextView = true
        view.font = HistoryLayout.detailFont
        view.textContainerInset = NSSize(width: HistoryLayout.spacing, height: HistoryLayout.spacing)
        view.setAccessibilityLabel(localized("history.remove.preview"))
        let scroll = NSScrollView(frame: view.frame)
        scroll.hasVerticalScroller = true
        scroll.documentView = view
        alert.accessoryView = scroll
    }

    private func executeRemoval(_ request: HistoryRemovalRequest, preview: HistoryRemovalPreview, source: URL) {
        guard ApplicationSession.current?.isDebug != true || removalFixture else { return }
        guard canExecuteRemoval() else {
            finishRemoval(localized("history.remove.media_busy"))
            return
        }
        removalExecuting = true
        status.stringValue = localized("history.remove.running")
        progress.startAnimation(nil)
        let query = removalQuery
        DispatchQueue.global(qos: .utility).async { [weak self] in
            let result = Swift.Result { try HistoryRemovalReceipt.decode(query(request, source), preview: preview) }
            DispatchQueue.main.async {
                guard let self else { return }
                do {
                    let receipt = try result.get()
                    let receiptDetail = receipt.detail(privacy: self.privacyEnabled)
                    let sessions = Set(request.force_sessions ?? [])
                    let runs = Set(request.runs ?? [])
                    let removed = self.entries.filter { entry in
                        sessions.contains(entry.stamp) || entry.context?.run_id.map {
                            runs.contains(HistoryRunSelection(session_id: entry.stamp, run_id: $0))
                        } == true
                    }
                    let removedIDs = Set(removed.map(\.id))
                    self.entries.removeAll { removedIDs.contains($0.id) }
                    if !self.removalFixture {
                        for entry in removed {
                            if let run = entry.context?.run_id { self.onRemoved?(source, entry.stamp, run) }
                        }
                    }
                    self.applyFilter()
                    self.finishRemoval(receiptDetail)
                    if !self.removalFixture { self.refresh(directory: source) }
                    if let window = self.window, window.isVisible {
                        let alert = NSAlert()
                        alert.messageText = receipt.title
                        alert.informativeText = localized(request.isForced ? "history.force.scope" : "history.remove.scope")
                        Self.setRemovalDetails(receiptDetail, on: alert)
                        alert.alertStyle = receipt.status == "completed" ? .informational : .warning
                        alert.beginSheetModal(for: window)
                    }
                } catch {
                    // A failed response can follow a committed transaction; never claim that nothing changed.
                    self.finishRemoval(error.localizedDescription)
                    self.detail.string = error.localizedDescription
                }
            }
        }
    }

    func showRemovalFixture() {
        removalFixture = true
        var fixture = HistoryEntry(id: "fixture:0", stamp: "fixture-session", audit: directory.appendingPathComponent("history.sqlite3"), timestamp: "2026-10-25T09:30:00Z")
        fixture.context = HistoryContext(schema_version: 1, inputs: ["/synthetic/Private holiday photographs"], output: nil,
            backup: nil, mode: "standard", dry_run: false, in_place: false, shortest_path: false,
            version: "0.12.0", retry: nil, resume: nil, no_resume: nil, output_sequence: 0, run_id: "fixture-run-one")
        fixture.finished = HistoryFinished(schema_version: 1, outcome: "completed", error: nil, output_sequence: 4,
                                           completed_with_file_errors: nil, photos_quarantine_blocked: nil)
        fixture.summary = HistorySummary(schema_version: 1, count_scope: "processor_outcomes",
            img: HistoryMedia(active: true, succeeded: 12, skipped: 2, ignored: 0, failed: 0, unprocessed: 0, exit_code: 0),
            vid: HistoryMedia(active: false, succeeded: nil, skipped: nil, ignored: nil, failed: nil, unprocessed: nil, exit_code: nil),
            integrity: HistorySummary.Integrity(state: "CLEAN", issue_count: 0), failed_files: [], skipped_files: [])
        var second = HistoryEntry(id: "fixture:1", stamp: "fixture-session-two", audit: fixture.audit, timestamp: "2026-10-25T09:00:00Z",
            context: fixture.context, summary: fixture.summary, finished: fixture.finished)
        second.context = HistoryContext(schema_version: 1, inputs: ["/synthetic/Second private folder"], output: nil,
            backup: nil, mode: "standard", dry_run: false, in_place: false, shortest_path: false,
            version: "0.12.0", retry: nil, resume: nil, no_resume: nil, output_sequence: 0, run_id: "fixture-run-two")
        let legacy = HistoryEntry(id: "fixture:2", stamp: "fixture-legacy", audit: fixture.audit,
                                  timestamp: "2026-10-25T08:30:00Z", legacy: true)
        entries = [fixture, second, legacy]
        removalQuery = historyRemovalFixtureOutput
        applyFilter()
        show()
    }

    @objc private func exportSelectedRun() {
        guard !privacyEnabled, exportButton.isEnabled, let entry = selected, let window, window.isVisible else { return }
        let token = UUID()
        exportGeneration = token
        exportBusy = true
        refreshButton.isEnabled = false
        updateActions()
        let chooser = NSSavePanel()
        chooser.title = localized("history.export.title")
        chooser.message = localized("history.export.scope")
        chooser.allowedContentTypes = [.json]
        chooser.isExtensionHidden = false
        chooser.nameFieldStringValue = "MFB-diagnostics-" + UUID().uuidString + ".json"
        chooser.beginSheetModal(for: window) { [weak self] response in
            guard let self, self.exportGeneration == token else { return }
            guard response == .OK, let destination = chooser.url else {
                self.finishExport(localized("history.export.cancelled")); return
            }
            guard self.window?.isVisible == true, self.selected?.id == entry.id else {
                self.finishExport(localized("history.export.cancelled")); return
            }
            self.status.stringValue = localized("history.export.running")
            self.progress.startAnimation(nil)
            DispatchQueue.global(qos: .utility).async { [weak self] in
                let result = Swift.Result {
                    try HistoryDiagnosticStaging.prepare(HistoryStore.diagnosticArtifact(for: entry), destination: destination)
                }
                DispatchQueue.main.async { [weak self] in
                    guard let self, !self.privacyEnabled, self.exportGeneration == token, self.window?.isVisible == true,
                          self.selected?.id == entry.id else {
                        if case let .success(staging) = result {
                            do { try staging.discard() }
                            catch { fputs("MFB: cancelled diagnostic export cleanup failed: \(error.localizedDescription)\n", stderr) }
                        }
                        if let self, self.exportGeneration == token { self.finishExport(localized("history.export.cancelled")) }
                        return
                    }
                    do {
                        // Publication stays on the main queue so a processed close/selection change cannot race it.
                        try result.get().publish()
                        self.finishExport(localized("history.export.completed", destination.path))
                    } catch { self.finishExport(error.localizedDescription) }
                }
            }
        }
    }
    @objc private func openLog() {
        if let entry = selected, entry.hasStoredOutput {
            cancelIssueScan()
            detailMode.selectedSegment = 1
            updateActions()
            loadOutput(entry: entry)
            return
        }
        guard !privacyEnabled, let url = selected?.logs.first, HistoryStore.regularFile(url), NSWorkspace.shared.open(url) else {
            status.stringValue = localized("history.issue.open_log"); return
        }
    }

    private func resetOutput() {
        clearCleanupDetails()
        clearFailureDetails()
        cancelIssueScan()
        batchIssueResult = nil
        ignoredSources = nil
        ignoredView.reset(localized("history.ignored.loading"))
        comparisonIssues = nil
        outputGeneration = UUID()
        outputLoading = false
        outputPage = nil
        outputFilter.selectedSegment = 0
        detailMode.selectedSegment = 0
    }

    @objc private func detailModeChanged() {
        clearCleanupDetails()
        clearFailureDetails()
        if privacyEnabled, detailMode.selectedSegment == 4 { detailMode.selectedSegment = 0 }
        if selectedEntries.count == 2 {
            if detailMode.selectedSegment == 2 {
                if let issues = comparisonIssues { displayFailureComparison(issues) }
                else { loadFailureComparison(entries: selectedEntries) }
            } else {
                cancelIssueScan()
                detail.string = Self.renderComparison(selectedEntries, privacy: privacyEnabled)
                updateHistoryStatus()
            }
            updateActions()
            return
        }
        guard selected != nil else { showSelected(); return }
        outputGeneration = UUID()
        outputLoading = false
        if ![2, 3, 4].contains(detailMode.selectedSegment)
            || (issueScanControl != nil && issueScanIsIgnored != (detailMode.selectedSegment == 4)) { cancelIssueScan() }
        if detailMode.selectedSegment == 0 {
            detail.string = selected.map { Self.render($0, privacy: privacyEnabled) } ?? localized("history.select")
            updateHistoryStatus()
        }
        else if detailMode.selectedSegment == 2 {
            filterFailedFiles()
            updateHistoryStatus()
            if batchIssueResult == nil, issueScanControl == nil, let entry = selected, entry.hasStoredOutput { loadBatchIssues(entry: entry) }
        }
        else if detailMode.selectedSegment == 3 {
            if batchIssueResult != nil { renderBatchIssues() }
            else if issueScanControl == nil, let entry = selected { loadBatchIssues(entry: entry) }
        }
        else if detailMode.selectedSegment == 4 {
            if let ignoredSources { ignoredView.show(ignoredSources) }
            else if issueScanControl == nil, let entry = selected { loadBatchIssues(entry: entry) }
        }
        else if outputPage != nil { renderOutput() }
        else if let entry = selected { loadOutput(entry: entry) }
        updateActions()
    }

    private var selectedFailedPath: String? {
        guard selected != nil, failedPaths.indices.contains(failedTable.selectedRow) else { return nil }
        return failedPaths[failedTable.selectedRow]
    }

    private var selectedRecordedFileURL: URL? {
        guard failureDisplayRows.indices.contains(failedTable.selectedRow) else { return nil }
        let row = failureDisplayRows[failedTable.selectedRow]
        let path = row.absolutePath ?? row.path
        guard path.hasPrefix("/"), !path.utf8.contains(0) else { return nil }
        return URL(fileURLWithPath: path)
    }

    private var selectedFailedURL: URL? {
        guard let url = selectedRecordedFileURL, HistoryStore.regularFile(url) else { return nil }
        return url
    }

    private static func failureRows(_ paths: [String], query: String) -> (paths: [String], matches: Int) {
        var shown: [String] = []
        var matches = 0
        var bytes = 0
        for path in paths where query.isEmpty || path.localizedCaseInsensitiveContains(query) {
            matches += 1
            let length = path.utf8.count
            if shown.count < HistoryStore.maximumOutputLines, length <= HistoryStore.maximumOutputBytes - bytes {
                shown.append(path)
                bytes += length
            }
        }
        return (shown, matches)
    }

    private func filterFailedFiles() {
        clearFailureDetails()
        let paths = selected?.summary?.failed_files ?? []
        let query = failedSearch.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
        let grouped = Dictionary(grouping: batchIssueResult?.fileFailures ?? [], by: FailureSourceKey.init)
        let sourceRows = grouped.map { key, failures -> FailureDisplayRow in
            let observations = FailureObservation.group(failures)
            let reason = Self.failureRowReason(observations)
            return FailureDisplayRow(path: key.sourcePath, absolutePath: key.absolutePath,
                                     reason: reason, source: key, observations: observations)
        }.sorted { $0.source!.ordering.lexicographicallyPrecedes($1.source!.ordering) }
        let recordedPaths = Set(sourceRows.filter { row in
            row.observations.contains { $0.failure.failure_phase != .sourceCleanup }
        }.map { Data($0.path.utf8) })
        let cleanupPaths = Set(sourceRows.filter { row in
            row.observations.contains { $0.failure.failure_phase == .sourceCleanup }
        }.map { Data($0.path.utf8) })
        var seenPaths = Set<Data>()
        let missingRows = paths.filter {
            let bytes = Data($0.utf8)
            return !recordedPaths.contains(bytes) && seenPaths.insert(bytes).inserted
        }.map {
            FailureDisplayRow(path: $0, absolutePath: nil, reason: localized(cleanupPaths.contains(Data($0.utf8))
                ? "history.file_failure.failure_reason_unknown" : "history.file_failure.not_recorded"),
                              source: nil, observations: [])
        }
        let candidates = sourceRows + missingRows
        var matches = 0
        var bytes = 0
        failureDisplayRows = []
        for row in candidates where query.isEmpty || row.searchable.localizedCaseInsensitiveContains(query) {
            matches += 1
            let length = row.path.utf8.count + row.reason.utf8.count + (row.absolutePath?.utf8.count ?? 0)
            if failureDisplayRows.count < HistoryStore.maximumOutputLines, length <= HistoryStore.maximumOutputBytes - bytes {
                failureDisplayRows.append(row)
                bytes += length
            }
        }
        failedPaths = failureDisplayRows.map(\.path)
        failedTable.deselectAll(nil)
        failedTable.reloadData()
        failedStatusBase = (candidates.isEmpty ? localized("history.failed_files.empty")
            : localized("history.failed_files.range", failedPaths.count, matches, candidates.count))
            + "\n" + (batchIssueResult == nil ? localized("history.failed_files.note")
                : localized("history.file_failure.source_observations", sourceRows.count, batchIssueResult!.fileFailures.count)
                    + "\n" + localized("history.file_failure.note"))
        updateActions()
    }

    private func clearCleanupDetails() {
        cleanupDetailGeneration = UUID()
        if let alert = cleanupDetailAlert, let window, window.attachedSheet === alert.window {
            window.endSheet(alert.window)
        }
        cleanupDetailAlert = nil
    }

    private static func cleanupDirectories(for entry: HistoryEntry, privacy: Bool = false) -> [URL] {
        guard !entry.outputCleanupInvalid else { return [] }
        return entry.outputCleanups.compactMap { receipt in
            if privacy && !receipt.needsAttention { return nil }
            let url = URL(fileURLWithPath: receipt.output_path)
            guard let values = try? url.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey]),
                  values.isDirectory == true, values.isSymbolicLink != true else { return nil }
            return url
        }
    }

    private static func cleanupInventoryPath(for entry: HistoryEntry) -> String? {
        guard entry.context?.checkpointedMedia == true, entry.finished != nil, !entry.outputCleanupInvalid,
              let run = entry.context?.run_id, validHistoryIdentity(run),
              entry.outputCleanups.count == 1, let receipt = entry.outputCleanups.first,
              receipt.run_id == run, FastImgDeliveryReceipt.absolute(receipt.output_path) else { return nil }
        return receipt.output_path
    }

    private static func cleanupDetailText(for entry: HistoryEntry, privacy: Bool = false,
                                          currentInventory: String? = nil) throws -> String {
        let currentDetails = currentInventory.map { [localized("cleanup.inventory.title"),
            localized("cleanup.inventory.scope"), $0].joined(separator: "\n") }
        let historicalDetails = entry.historicalOutputCleanupInvalid ? localized("cleanup.historical.invalid")
            : entry.historicalOutputCleanup?.detail(privacy: privacy)
        if privacy {
            return ([localized("privacy.display.scope")] + [currentDetails].compactMap { $0 }
                + [localized("cleanup.history_title")]
                + [entry.recoveryCleanupReceipt?.statusText].compactMap { $0 }
                + entry.outputCleanups.filter(\.needsAttention).map { $0.detailText(privacy: true) }
                + (entry.outputCleanupInvalid ? [localized("cleanup.invalid")] : [])
                + [historicalDetails].compactMap { $0 }).joined(separator: "\n\n")
        }
        let data = try JSONSerialization.data(withJSONObject: entry.outputCleanupRecord(), options: [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes])
        let details = entry.outputCleanupInvalid ? localized("cleanup.invalid") : entry.outputCleanups.isEmpty
            ? localized("cleanup.not_recorded") : entry.outputCleanups.map(\.detailText).joined(separator: "\n\n")
        return ([currentDetails].compactMap { $0 }
            + [localized("cleanup.history_title")]
            + [entry.recoveryCleanupReceipt?.statusText].compactMap { $0 } + [details]
            + [historicalDetails].compactMap { $0 }
            + [localized("history.file_failure.detail.json"), String(decoding: data, as: UTF8.self)]).joined(separator: "\n\n")
    }

    @objc private func openCleanupDetails() { presentCleanupDetails() }

    private func presentCleanupDetails(inventoryFixture: CurrentCleanupInventory? = nil) {
        guard cleanupButton.isEnabled, let entry = selected, let window, window.attachedSheet == nil else { return }
        do {
            let queryPath = isBackgroundSelfTest ? nil : Self.cleanupInventoryPath(for: entry)
            let privacy = privacyEnabled
            let currentInventory = inventoryFixture?.detail(privacy: privacy)
                ?? queryPath.map { _ in localized("cleanup.inventory.loading") }
            let text = try Self.cleanupDetailText(for: entry, privacy: privacy, currentInventory: currentInventory)
            let alert = NSAlert()
            alert.alertStyle = .informational
            alert.messageText = localized("cleanup.inspect")
            alert.informativeText = localized("cleanup.inspect.note")
            let textView = NSTextView(frame: NSRect(x: 0, y: 0, width: 600, height: 320))
            textView.string = text
            textView.isEditable = false
            textView.isSelectable = true
            textView.isHorizontallyResizable = false
            textView.isVerticallyResizable = true
            textView.minSize = .zero
            textView.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
            textView.autoresizingMask = [.width]
            textView.textContainer?.widthTracksTextView = true
            textView.font = HistoryLayout.detailFont
            textView.textContainerInset = NSSize(width: HistoryLayout.spacing, height: HistoryLayout.spacing)
            textView.setAccessibilityLabel(localized("cleanup.inspect"))
            let scroll = NSScrollView(frame: textView.frame)
            scroll.hasVerticalScroller = true
            scroll.documentView = textView
            alert.accessoryView = scroll
            alert.addButton(withTitle: localized("history.file_failure.detail.close"))
            let copy = alert.addButton(withTitle: localized(privacy ? "privacy.display.copy_visible" : "cleanup.inspect.copy"))
            copy.isEnabled = queryPath == nil
            let reveal = alert.addButton(withTitle: localized("cleanup.inspect.reveal"))
            reveal.isEnabled = !Self.cleanupDirectories(for: entry, privacy: privacyEnabled).isEmpty
            if !reveal.isEnabled { reveal.toolTip = localized("cleanup.inspect.unavailable") }
            let recoverySelection = entry.cleanupRecoverySelection
            let recovery = recoverySelection.flatMap { _ -> NSButton? in
                guard canRecoverCleanup(), onRecoverCleanup != nil, ApplicationSession.current?.isDebug != true else { return nil }
                return alert.addButton(withTitle: localized("cleanup.recovery.action"))
            }
            recovery?.setAccessibilityLabel(localized("cleanup.recovery.action"))
            let token = UUID()
            cleanupDetailGeneration = token
            cleanupDetailAlert = alert
            if isBackgroundSelfTest {
                // A sheet orders its hidden parent on screen even with a prohibited activation policy.
                // Build the same inspector for native layout and reset tests, but keep presentation interactive-only.
                alert.layout()
                return
            }
            alert.beginSheetModal(for: window) { [weak self] response in
                guard let self, self.cleanupDetailGeneration == token else { return }
                self.cleanupDetailAlert = nil
                if response == .alertSecondButtonReturn {
                    NSPasteboard.general.clearContents()
                    let copied = NSPasteboard.general.setString(textView.string, forType: .string)
                    self.status.stringValue = localized(copied
                        ? (privacy ? "history.copied" : "cleanup.inspect.copied")
                        : "cleanup.inspect.copy_failed")
                } else if response == .alertThirdButtonReturn {
                    let urls = Self.cleanupDirectories(for: entry, privacy: self.privacyEnabled)
                    guard !urls.isEmpty else {
                        self.status.stringValue = localized("cleanup.inspect.unavailable"); return
                    }
                    NSWorkspace.shared.activateFileViewerSelecting(urls)
                } else if recovery != nil, response.rawValue == NSApplication.ModalResponse.alertFirstButtonReturn.rawValue + 3,
                          let recoverySelection {
                    DispatchQueue.main.async { [weak self] in
                        self?.confirmCleanupRecovery(recoverySelection, selectedID: entry.id)
                    }
                }
            }
            if let queryPath {
                DispatchQueue.global(qos: .utility).async { [weak self] in
                    let result = try? queryCurrentCleanupInventory(queryPath)
                    DispatchQueue.main.async { [weak self] in
                        guard let self, self.cleanupDetailGeneration == token, self.privacyEnabled == privacy,
                              let alert = self.cleanupDetailAlert,
                              let scroll = alert.accessoryView as? NSScrollView,
                              let view = scroll.documentView as? NSTextView else { return }
                        let inventory = result?.detail(privacy: privacy) ?? localized("cleanup.inventory.unavailable")
                        view.string = (try? Self.cleanupDetailText(for: entry, privacy: privacy,
                            currentInventory: inventory)) ?? text
                        alert.buttons[1].isEnabled = true
                    }
                }
            }
        } catch { status.stringValue = error.localizedDescription }
    }

    private func confirmCleanupRecovery(_ selection: FastImgCleanupRecoverySelection, selectedID: String) {
        guard ApplicationSession.current?.isDebug != true, canRecoverCleanup(), onRecoverCleanup != nil,
              let window, window.attachedSheet == nil, selected?.id == selectedID,
              selected?.cleanupRecoverySelection == selection else { return }
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = localized("cleanup.recovery.title")
        alert.informativeText = localized("cleanup.recovery.info") + "\n\n"
            + localized("cleanup.recovery.target", DisplayPrivacy.path(selection.workingCopy, hidden: privacyEnabled))
        alert.addButton(withTitle: localized("alert.cancel"))
        let confirm = alert.addButton(withTitle: localized("cleanup.recovery.confirm"))
        confirm.hasDestructiveAction = true
        confirm.setAccessibilityLabel(localized("cleanup.recovery.confirm"))
        alert.beginSheetModal(for: window) { [weak self] response in
            guard response == .alertSecondButtonReturn, let self, self.canRecoverCleanup(),
                  ApplicationSession.current?.isDebug != true, self.selected?.id == selectedID,
                  self.selected?.cleanupRecoverySelection == selection else { return }
            self.onRecoverCleanup?(selection)
        }
    }

    private func clearFailureDetails() {
        failureDetailGeneration = UUID()
        if let alert = failureDetailAlert, let window, window.attachedSheet === alert.window {
            window.endSheet(alert.window)
        }
        failureDetailAlert = nil
    }

    private static func failureWorkerDetails(for source: FailureSourceKey, entry: HistoryEntry?, privacy: Bool) throws -> [String] {
        var lines = [localized("history.file_failure.worker.title"), localized("history.file_failure.worker.note")]
        guard let entry, !entry.invocationEvidenceInvalid, entry.context?.run_id == source.runID else {
            return lines + [localized("history.file_failure.worker.unavailable")]
        }
        let matches = entry.invocations.filter { $0.invocation_id == source.invocationID }
        guard matches.count == 1, let invocation = matches.first, invocation.valid,
              invocation.run_id == source.runID, invocation.pipeline == source.pipeline else {
            return lines + [localized("history.file_failure.worker.unavailable")]
        }
        func row(_ key: String, _ value: String) -> String { localized("history.detail.\(key)") + ": " + value }
        let unknown = localized("result.unknown")
        if privacy {
            // A worker can receive normal files alongside this failure; its paths and argv are not file-scoped.
            lines.append(localized("history.file_failure.worker.private"))
        } else {
            let encoder = JSONEncoder()
            encoder.outputFormatting = [.prettyPrinted, .withoutEscapingSlashes]
            lines += [row("worker_program", invocation.program_requested), row("worker_path", invocation.program_path ?? unknown),
                      row("worker_arguments", String(decoding: try encoder.encode(invocation.arguments), as: UTF8.self))]
        }
        if let bytes = invocation.binary.bytes, let hash = invocation.binary.blake3 {
            lines.append(row("worker_binary", "\(bytes) B · \(hash)"))
        } else {
            lines.append(row("worker_observation_error", privacy ? localized("privacy.display.hidden") : invocation.binary.diagnostic ?? unknown))
        }
        let observations = entry.workerExecutions[source.invocationID] ?? []
        guard !entry.workerExecutionEvidenceInvalid else {
            return lines + [localized("history.worker.execution.invalid")]
        }
        guard !observations.isEmpty else { return lines + [entry.executionWithoutPIDText(source.invocationID)] }
        guard observations.count <= 2, let first = observations.first, let last = observations.last,
              first.state == "spawned", observations.allSatisfy({
                  $0.valid && $0.run_id == source.runID && $0.invocation_id == source.invocationID
                      && $0.pipeline == source.pipeline && $0.pid == first.pid
              }), observations.count == 1 || last.state == "exited" else {
            return lines + [localized("history.worker.execution.invalid")]
        }
        lines.append(localized("history.worker.execution.pid", String(last.pid)))
        if last.state == "spawned" { lines.append(localized("history.worker.execution.spawned")) }
        else if let signal = last.signal { lines.append(localized("history.worker.execution.signal", String(signal))) }
        else { lines.append(localized("history.worker.execution.exited", last.exit_code.map(String.init) ?? unknown)) }
        return lines
    }

    private func failureDetailText(for row: FailureDisplayRow) throws -> String {
        guard let source = row.source, !row.observations.isEmpty else {
            throw HostError(message: localized("history.file_failure.not_recorded"))
        }
        let jsonEncoder = JSONEncoder()
        jsonEncoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        var lines = [localized("history.detail.run_id") + ": " + source.runID,
                     localized("history.detail.invocation_id") + ": " + source.invocationID,
                     localized("history.media.\(source.pipeline)") + ": " + source.pipeline,
                     localized("history.failed_files.path") + ": " + source.sourcePath,
                     localized("history.file_failure.detail.absolute_path") + ": " + (source.absolutePath ?? localized("result.unknown")),
                     localized("history.file_failure.detail.note"), ""]
        lines += try Self.failureWorkerDetails(for: source, entry: selected, privacy: privacyEnabled)
        if let entry = selected, entry.context?.checkpointedMedia == true, entry.context?.run_id == source.runID,
           source.pipeline == "img" {
            let verified = !entry.fastDeliveryInvalid && source.absolutePath.map { path in
                entry.fastDeliveries.contains { $0.recordsVerifiedSource(path, invocationID: source.invocationID) }
            } == true
            lines.append(localized(verified ? "history.file_failure.detail.source_hash_verified"
                : "history.file_failure.detail.source_hash_unknown"))
        }
        lines.append("")
        for observation in row.observations {
            let json = try jsonEncoder.encode(observation.failure)
            let phase = observation.failure.failure_phase?.label ?? localized("result.unknown")
            lines += [localized("history.file_failure.detail.phase", phase),
                      localized("history.file_failure.detail.format", observation.failure.detected_format?.label ?? localized("result.unknown")),
                      observation.failure.userReason, observation.failure.retryGuidance, observation.failure.message,
                      localized("history.file_failure.detail.observations", observation.repetitions)]
            if let sequenceLabel = observation.sequenceLabel { lines.append(sequenceLabel) }
            lines += [localized("history.file_failure.detail.json"), String(decoding: json, as: UTF8.self), ""]
        }
        if row.observations[0].failure.outputSequence != nil, let issues = batchIssueResult {
            let related = FailureObservation.group(issues.fileFailures.filter {
                $0.outputSequence != nil && source.matchesPathAcrossInvocations($0)
            })
            if !related.isEmpty {
                lines += [localized("history.file_failure.detail.related_title"),
                          localized("history.file_failure.detail.related_note"), ""]
                for observation in related {
                    let failure = observation.failure
                    lines += [localized("history.detail.invocation_id") + ": " + failure.invocation_id,
                              localized("history.file_failure.detail.phase", failure.failure_phase?.label ?? localized("result.unknown")),
                              localized("history.file_failure.detail.format", failure.detected_format?.label ?? localized("result.unknown")),
                              localized("history.file_failure.detail.reason_code", failure.reason_code ?? localized("result.unknown")),
                              failure.retryGuidance,
                              localized("history.file_failure.detail.observations", observation.repetitions)]
                    if let sequenceLabel = observation.sequenceLabel { lines.append(sequenceLabel) }
                    lines.append("")
                }
            }
        }
        return lines.joined(separator: "\n")
    }

    @objc private func openFailureDetails() {
        guard detailMode.selectedSegment == 2, refreshButton.isEnabled,
              failureDisplayRows.indices.contains(failedTable.selectedRow),
              let window else { return }
        let row = failureDisplayRows[failedTable.selectedRow]
        do {
            let text = try failureDetailText(for: row)
            let alert = NSAlert()
            alert.alertStyle = .informational
            alert.messageText = localized("history.file_failure.detail.title")
            alert.informativeText = localized("history.file_failure.detail.observations",
                row.observations.reduce(0) { $0 + $1.repetitions })
            let textView = NSTextView(frame: NSRect(x: 0, y: 0, width: 640, height: 340))
            textView.string = text
            textView.isEditable = false
            textView.isSelectable = true
            textView.isHorizontallyResizable = false
            textView.isVerticallyResizable = true
            textView.minSize = .zero
            textView.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
            textView.autoresizingMask = [.width]
            textView.textContainer?.widthTracksTextView = true
            textView.setAccessibilityLabel(localized("history.file_failure.detail.title"))
            textView.font = HistoryLayout.detailFont
            textView.textContainerInset = NSSize(width: HistoryLayout.spacing, height: HistoryLayout.spacing)
            let scroll = NSScrollView(frame: textView.frame)
            scroll.hasVerticalScroller = true
            scroll.documentView = textView
            alert.accessoryView = scroll
            alert.addButton(withTitle: localized("history.file_failure.detail.copy"))
            alert.addButton(withTitle: localized("history.file_failure.detail.close"))
            let token = UUID()
            failureDetailGeneration = token
            failureDetailAlert = alert
            alert.beginSheetModal(for: window) { [weak self] response in
                guard let self, self.failureDetailGeneration == token else { return }
                self.failureDetailAlert = nil
                if response == .alertFirstButtonReturn {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(text, forType: .string)
                    self.status.stringValue = localized("history.file_failure.detail.copied")
                }
            }
        } catch {
            status.stringValue = error.localizedDescription
        }
    }

    @objc private func copyFailedPath() {
        guard detailMode.selectedSegment == 2, refreshButton.isEnabled, let path = selectedFailedPath else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(path, forType: .string)
        status.stringValue = localized("history.copied")
    }

    @objc private func revealFailedPath() {
        guard detailMode.selectedSegment == 2, refreshButton.isEnabled else { return }
        guard let url = selectedFailedURL else { updateActions(); return }
        NSWorkspace.shared.activateFileViewerSelecting([url])
    }
    @objc private func outputFilterChanged() {
        outputGeneration = UUID()
        outputLoading = false
        renderOutput()
        updateActions()
    }
    @objc private func olderOutput() {
        guard let entry = selected, let page = outputPage, page.hasOlder else { return }
        loadOutput(entry: entry, cursor: page.rows.first?.sequence, direction: .older, upper: page.upper)
    }
    @objc private func newerOutput() {
        guard let entry = selected, let page = outputPage, page.hasNewer else { return }
        loadOutput(entry: entry, cursor: page.rows.last?.sequence, direction: .newer, upper: page.upper)
    }
    private func renderOutput() {
        guard let page = outputPage else { return }
        let end = page.shown == 0 ? 0 : page.firstOrdinal + Int64(page.shown) - 1
        let label = localized("history.output.range", page.firstOrdinal, end, page.total)
        func visibleContents(_ rows: [HistoryStore.Output.Row]) -> String {
            localized("history.output.visible_page", rows.count(where: { $0.line != nil }), page.shown)
        }
        if privacyEnabled {
            let rows = page.rows.filter { row in
                row.line.map { DisplayPrivacy.problemTone($0) != nil } ?? true
            }
            detail.string = label + "\n" + visibleContents(rows) + "\n" + localized("privacy.display.output_notice") + "\n\n"
                + rows.map { $0.line.flatMap(OutputCleanupReceipt.privateLogDetail) ?? $0.text }.joined(separator: "\n")
        } else if outputFilter.selectedSegment == 1 {
            let groups = page.diagnosticGroups
            let count = groups.reduce(0) { $0 + $1.count }
            let sections = groups.map { group in
                localized("history.output.diagnostic_group", group.pipeline ?? localized("result.unknown"),
                    group.phase.map { localized("log.phase.\($0)") } ?? localized("history.output.phase_unknown"),
                    localized("history.output.severity.\(group.severity)"), group.count, group.count - 1,
                    group.firstSequence, group.lastSequence) + "\n" + group.message
            }
            detail.string = label + "\n" + localized("history.output.diagnostic_groups", count, groups.count)
                + "\n" + localized("history.output.diagnostics_note") + "\n\n" + sections.joined(separator: "\n\n")
        } else {
            detail.string = label + "\n" + visibleContents(page.rows)
                + "\n\n" + page.rows.map(\.text).joined(separator: "\n")
        }
        detail.scrollToBeginningOfDocument(nil)
        status.stringValue = label
    }
    private func loadOutput(entry: HistoryEntry, cursor: Int64? = nil,
                            direction: HistoryStore.OutputDirection = .older, upper: Int64? = nil) {
        let token = UUID()
        outputGeneration = token
        outputLoading = true
        status.stringValue = localized("history.output.loading")
        updateActions()
        DispatchQueue.global(qos: .utility).async { [weak self] in
            let result = Swift.Result { try HistoryStore.output(for: entry, cursor: cursor, direction: direction, upperSnapshot: upper) }
            DispatchQueue.main.async {
                guard let self, self.outputGeneration == token, self.selected?.id == entry.id else { return }
                self.outputLoading = false
                switch result {
                case let .success(output):
                    self.outputPage = output
                    self.renderOutput()
                case let .failure(error):
                    self.outputPage = nil
                    self.outputFilter.selectedSegment = 0
                    self.status.stringValue = error.localizedDescription
                    self.detail.string = error.localizedDescription
                }
                self.updateActions()
            }
        }
    }

    private func cancelIssueScan() {
        issueGeneration = UUID()
        issueScanControl?.cancel()
        issueScanControl = nil
    }

    private struct FailureComparisonKey: Hashable {
        let pipeline: String
        let path: String
        let absolutePath: String?
        let message: String?
        let code: String?
        let phase: HistoryFileFailure.Phase?
        let format: HistoryFileFailure.ContentFormat?

        init(_ failure: HistoryFileFailure, includeMessage: Bool) {
            pipeline = failure.pipeline
            path = failure.source_path
            absolutePath = failure.absolute_path
            message = includeMessage ? failure.message : nil
            code = failure.reason_code
            phase = failure.failure_phase
            format = failure.detected_format
        }

        static func == (lhs: Self, rhs: Self) -> Bool {
            lhs.pipeline == rhs.pipeline && lhs.code == rhs.code && lhs.phase == rhs.phase && lhs.format == rhs.format
                && lhs.path.utf8.elementsEqual(rhs.path.utf8)
                && lhs.absolutePath.map { Data($0.utf8) } == rhs.absolutePath.map { Data($0.utf8) }
                && lhs.message.map { Data($0.utf8) } == rhs.message.map { Data($0.utf8) }
        }

        func hash(into hasher: inout Hasher) {
            hasher.combine(pipeline); hasher.combine(code); hasher.combine(phase); hasher.combine(format)
            hasher.combine(Data(path.utf8)); hasher.combine(absolutePath.map { Data($0.utf8) })
            hasher.combine(message.map { Data($0.utf8) })
        }

        var ordering: [String] { [path, absolutePath ?? "", pipeline, message ?? "", code ?? "", phase?.rawValue ?? "", format?.rawValue ?? ""] }

        static func precedes(_ lhs: Self, _ rhs: Self) -> Bool {
            for (left, right) in zip(lhs.ordering, rhs.ordering) where !left.utf8.elementsEqual(right.utf8) {
                return left.utf8.lexicographicallyPrecedes(right.utf8)
            }
            return false
        }
    }

    fileprivate static func renderFailureComparison(_ results: [HistoryStore.BatchIssues]) throws -> String {
        guard results.count == 2 else { throw HostError(message: localized("history.compare.select_two")) }
        var sections = [localized("history.compare.failures"), localized("history.compare.failures.note")]
        for (index, result) in results.enumerated() {
            sections.append(localized("history.compare.batch", index + 1) + "\n"
                + localized(result.endSource == "snapshot_only" ? "history.batch_issues.scope_snapshot" : "history.batch_issues.scope_closed",
                            result.scannedRows, result.start, result.upper))
        }

        func renderGroups(_ observations: [[FailureComparisonKey: Int]]) throws -> [String] {
            let keys = Set(observations[0].keys).union(observations[1].keys)
            guard keys.count <= HistoryStore.maximumOutputLines else {
                throw HostError(message: localized("history.batch_issues.limit"))
            }
            let shared = keys.filter { observations[0][$0] != nil && observations[1][$0] != nil }
            let first = keys.filter { observations[1][$0] == nil }
            let second = keys.filter { observations[0][$0] == nil }
            var rendered = [localized("history.compare.failures.totals", shared.count, first.count, second.count)]
            for (label, group) in [("shared", shared), ("first_only", first), ("second_only", second)] {
                var lines = [localized("history.compare.failures.\(label)")]
                for key in group.sorted(by: FailureComparisonKey.precedes) {
                    lines += ["", localized("history.media.\(key.pipeline)") + ": " + key.path,
                              localized("history.compare.failures.observations", observations[0][key] ?? 0, observations[1][key] ?? 0),
                              localized("history.file_failure.detail.phase", key.phase?.label ?? localized("result.unknown")),
                              localized("history.file_failure.detail.format", key.format?.label ?? localized("result.unknown"))]
                    if let message = key.message { lines.append(message) }
                    if let absolute = key.absolutePath, !absolute.utf8.elementsEqual(key.path.utf8) { lines.append(absolute) }
                    if let code = key.code { lines.append(code) }
                }
                if group.isEmpty { lines.append(localized("history.compare.failures.empty")) }
                rendered.append(lines.joined(separator: "\n"))
            }
            return rendered
        }

        let exact = results.map { result in
            Dictionary(grouping: result.fileFailures, by: { FailureComparisonKey($0, includeMessage: true) }).mapValues(\.count)
        }
        let exactSections = [localized("history.compare.failures.exact")] + (try renderGroups(exact))
        let exactText = (sections + exactSections).joined(separator: "\n\n")
        guard exactText.utf8.count <= HistoryStore.maximumOutputBytes else {
            throw HostError(message: localized("history.batch_issues.limit"))
        }

        let structured = results.map { result in
            result.fileFailures.reduce(into: [FailureComparisonKey: Int]()) { groups, failure in
                guard failure.absolute_path != nil, failure.reason_code != nil, failure.failure_phase != nil else { return }
                groups[FailureComparisonKey(failure, includeMessage: false), default: 0] += 1
            }
        }
        let withoutStructured = results.enumerated().map { index, result in
            result.fileFailures.count - structured[index].values.reduce(0, +)
        }
        guard structured.contains(where: { !$0.isEmpty }) else { return exactText }

        let structuredHeader = [localized("history.compare.failures.structured"),
            localized("history.compare.failures.structured.note"),
            localized("history.compare.failures.structured.incomplete", withoutStructured[0], withoutStructured[1])]
        let withGroups = (sections + structuredHeader + (try renderGroups(structured)) + exactSections)
            .joined(separator: "\n\n")
        return withGroups.utf8.count <= HistoryStore.maximumOutputBytes ? withGroups : exactText
    }

    private func displayFailureComparison(_ results: [HistoryStore.BatchIssues]) {
        do {
            let identities = selectedEntries.enumerated().map { index, entry in
                localized("history.compare.batch", index + 1) + ": " + entry.stamp + " · " + Self.timestampLabel(entry.timestamp)
                    + "\n" + localized("history.detail.run_id") + ": " + (entry.context?.run_id ?? localized("result.unknown"))
            }
            let text = identities.joined(separator: "\n\n") + "\n\n" + (try Self.renderFailureComparison(results))
            guard text.utf8.count <= HistoryStore.maximumOutputBytes else { throw HostError(message: localized("history.batch_issues.limit")) }
            detail.string = text
        }
        catch { detail.string = error.localizedDescription }
        detail.scrollToBeginningOfDocument(nil)
        updateHistoryStatus()
    }

    private func loadFailureComparison(entries: [HistoryEntry]) {
        cancelIssueScan()
        let token = UUID()
        issueGeneration = token
        let control = HistoryStore.IssueScanControl()
        issueScanControl = control
        comparisonIssues = nil
        detail.string = localized("history.compare.failures.loading")
        status.stringValue = detail.string
        updateActions()
        DispatchQueue.global(qos: .utility).async { [weak self] in
            let result = Swift.Result { try entries.map { try HistoryStore.batchIssues(for: $0, control: control) } }
            DispatchQueue.main.async {
                guard let self, self.issueGeneration == token, self.selectedEntries.map(\.id) == entries.map(\.id),
                      self.detailMode.selectedSegment == 2, !control.isCancelled else { return }
                self.issueScanControl = nil
                switch result {
                case let .success(issues):
                    self.comparisonIssues = issues
                    self.displayFailureComparison(issues)
                case let .failure(error):
                    self.comparisonIssues = nil
                    self.detail.string = error.localizedDescription + "\n" + localized("history.compare.failures.unavailable")
                    self.status.stringValue = error.localizedDescription
                }
                self.updateActions()
            }
        }
    }

    private func renderBatchIssues() {
        guard let result = batchIssueResult else { return }
        let scope = localized(result.endSource == "snapshot_only" ? "history.batch_issues.scope_snapshot"
            : "history.batch_issues.scope_closed", result.scannedRows, result.start, result.upper)
        let totals = localized("history.batch_issues.totals", result.occurrences, result.groups.count)
        let sections = result.groups.map { group -> String in
            var section = localized("history.output.diagnostic_group", group.pipeline ?? localized("result.unknown"),
                group.phase.map { localized("log.phase.\($0)") } ?? localized("history.batch_issues.phase_unknown"),
                localized("history.output.severity.\(group.severity)"), group.count, group.count - 1,
                group.firstSequence, group.lastSequence) + "\n"
            if privacyEnabled, let cleanup = OutputCleanupReceipt.privateLogDetail(group.message) {
                return section + cleanup
            }
            section += group.message
            section += "\n" + localized("history.batch_issues.original_first") + "\n" + group.firstOriginal
            if group.lastSequence != group.firstSequence {
                section += "\n" + localized("history.batch_issues.original_last") + "\n" + group.lastOriginal
            }
            return section
        }
        detail.string = [localized("history.batch_issues.title"), scope, totals,
            localized("history.batch_issues.note"), "", sections.isEmpty ? localized("history.batch_issues.empty")
                : sections.joined(separator: "\n\n")].joined(separator: "\n")
        detail.scrollToBeginningOfDocument(nil)
        status.stringValue = totals
    }

    private func loadBatchIssues(entry: HistoryEntry) {
        cancelIssueScan()
        let token = UUID()
        issueGeneration = token
        let control = HistoryStore.IssueScanControl()
        issueScanControl = control
        let ignoredOnly = detailMode.selectedSegment == 4
        issueScanIsIgnored = ignoredOnly
        if ignoredOnly {
            ignoredSources = nil
            ignoredView.reset(localized("history.ignored.loading"))
        } else { batchIssueResult = nil }
        detail.string = localized("history.batch_issues.loading")
        if detailMode.selectedSegment == 2 { failedStatusBase = localized("history.file_failure.loading") }
        status.stringValue = detail.string
        updateActions()
        DispatchQueue.global(qos: .utility).async { [weak self] in
            let result = Swift.Result { try HistoryStore.batchIssues(for: entry, control: control, ignoredOnly: ignoredOnly) }
            DispatchQueue.main.async {
                guard let self, self.issueGeneration == token, self.selected?.id == entry.id,
                      (ignoredOnly ? self.detailMode.selectedSegment == 4 : [2, 3].contains(self.detailMode.selectedSegment)), !control.isCancelled else { return }
                self.issueScanControl = nil
                switch result {
                case let .success(issues):
                    if ignoredOnly {
                        self.ignoredSources = issues.ignoredSources
                        self.ignoredView.show(issues.ignoredSources)
                        self.updateHistoryStatus()
                    } else {
                        self.batchIssueResult = issues
                        if self.detailMode.selectedSegment == 2 {
                            self.filterFailedFiles()
                            self.updateHistoryStatus()
                        }
                        else { self.renderBatchIssues() }
                    }
                case let .failure(error):
                    if ignoredOnly {
                        self.ignoredSources = nil
                        self.ignoredView.reset(error.localizedDescription)
                    } else {
                        self.batchIssueResult = nil
                        self.detail.string = error.localizedDescription
                        if self.detailMode.selectedSegment == 2 {
                            self.filterFailedFiles()
                            self.failedStatusBase = error.localizedDescription + "\n" + localized("history.file_failure.not_recorded")
                        }
                    }
                    self.status.stringValue = error.localizedDescription
                }
                self.updateActions()
            }
        }
    }
    @objc private func revealAudit() {
        guard let url = selected?.audit, HistoryStore.regularFile(url) else {
            status.stringValue = localized("history.issue.read"); return
        }
        NSWorkspace.shared.activateFileViewerSelecting([url])
    }
    private var visibleCopyText: String {
        if !failedContent.isHidden {
            return ([failedStatus.stringValue] + failureDisplayRows.map { $0.path + "\n" + $0.reason }).joined(separator: "\n")
        }
        return detail.string
    }

    @objc private func copySources() {
        if privacyEnabled {
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(visibleCopyText, forType: .string)
            status.stringValue = localized("history.copied")
            return
        }
        var seen = Set<String>()
        let paths = selectedEntries.flatMap { $0.context?.inputs ?? [] }.filter { seen.insert($0).inserted }
        guard !paths.isEmpty else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(paths.joined(separator: "\n"), forType: .string)
        status.stringValue = localized("history.copied")
    }

    fileprivate func validateCleanupActionForSelfTest(_ entry: HistoryEntry) throws {
        entries = [entry]
        filter.selectedSegment = 0
        search.stringValue = ""
        applyFilter()
        show()
        canRecoverCleanup = { true }
        onRecoverCleanup = { _ in preconditionFailure("Cleanup started without confirmation") }
        presentCleanupDetails()
        guard let alert = cleanupDetailAlert, alert.buttons.count == 4,
              alert.buttons[3].title == localized("cleanup.recovery.action"),
              alert.buttons[3].accessibilityLabel() == alert.buttons[3].title,
              window?.attachedSheet == nil, !alert.window.isVisible else {
            throw HostError(message: "The cleanup recovery action was missing or exposed to the background self-test")
        }
        clearCleanupDetails()
        canRecoverCleanup = { false }
        presentCleanupDetails()
        guard cleanupDetailAlert?.buttons.count == 3 else {
            throw HostError(message: "The cleanup recovery action was enabled while another operation was busy")
        }
        window?.close()
    }

    fileprivate func validateCleanupForSelfTest(_ entry: HistoryEntry, inventory: CurrentCleanupInventory) throws {
        entries = [entry]
        filter.selectedSegment = 0
        search.stringValue = ""
        applyFilter()
        show()
        guard cleanupButton.isEnabled else { throw HostError(message: "Cleanup inspection is missing for a recorded Fast IMG batch") }
        let text = try Self.cleanupDetailText(for: entry, currentInventory: inventory.detail(privacy: false))
        guard Self.cleanupInventoryPath(for: entry) == inventory.output_path,
              text.contains(entry.context!.run_id!), text.contains("\"removed_files\""),
              text.contains("\"outcome\""), text.contains("\"residual\""),
              text.contains(localized("cleanup.inventory.title")), text.contains("private-inventory.fixture") else {
            throw HostError(message: "Cleanup inspection lost the run-bound receipt or current observation")
        }
        let privateText = try Self.cleanupDetailText(for: entry, privacy: true,
                                                     currentInventory: inventory.detail(privacy: true))
        guard privateText.contains(localized("cleanup.inventory.title")), !privateText.contains("private-inventory.fixture") else {
            throw HostError(message: "Private cleanup inspection disclosed a current sample path")
        }
        presentCleanupDetails(inventoryFixture: inventory)
        guard let alert = cleanupDetailAlert, window?.attachedSheet == nil,
              !alert.window.isVisible, window?.isVisible == false,
              alert.window.contentView?.subviews.isEmpty == false,
              alert.buttons.count == 3, alert.buttons[1].title == localized("cleanup.inspect.copy"),
              alert.buttons[2].isEnabled == false,
              let scroll = alert.accessoryView as? NSScrollView, let view = scroll.documentView as? NSTextView,
              !view.isEditable, view.isSelectable, !scroll.hasHorizontalScroller,
              view.string == text else { throw HostError(message: "Cleanup inspector is not read-only or enables an unavailable folder") }
        resetOutput()
        guard cleanupDetailAlert == nil, window?.attachedSheet == nil else {
            throw HostError(message: "A stale cleanup inspector remained after selection reset")
        }
        var old = entry
        old.outputCleanups = []
        guard try Self.cleanupDetailText(for: old).contains(localized("cleanup.not_recorded")),
              Self.cleanupDirectories(for: old).isEmpty, Self.cleanupInventoryPath(for: old) == nil else {
            throw HostError(message: "Missing cleanup evidence invented actionable folders")
        }
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false)
        defer {
            do { try FileManager.default.removeItem(at: root) }
            catch { fputs("MFB: cleanup inspector fixture removal failed: \(error.localizedDescription)\n", stderr) }
        }
        let folder = root.appendingPathComponent("output\n映像", isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: false)
        let recorded = entry.outputCleanups[0]
        var current = entry
        current.outputCleanups = [OutputCleanupReceipt(schema_version: 1, run_id: recorded.run_id, output_path: folder.path,
            outcome: recorded.outcome, removed_files: recorded.removed_files, already_absent_files: recorded.already_absent_files,
            pruned_directories: recorded.pruned_directories, error: recorded.error)]
        guard Self.cleanupDirectories(for: current).map(\.path) == [folder.path] else {
            throw HostError(message: "An accessible recorded directory cannot be located")
        }
        try FileManager.default.removeItem(at: folder)
        try FileManager.default.createSymbolicLink(at: folder, withDestinationURL: root)
        guard Self.cleanupDirectories(for: current).isEmpty else {
            throw HostError(message: "A replaced directory symlink became a cleanup action")
        }
        try FileManager.default.removeItem(at: folder)
        try Data("synthetic non-directory".utf8).write(to: folder)
        guard Self.cleanupDirectories(for: current).isEmpty else {
            throw HostError(message: "A regular file became an output folder action")
        }
        current.outputCleanupInvalid = true
        guard Self.cleanupDirectories(for: current).isEmpty,
              try Self.cleanupDetailText(for: current).contains(localized("cleanup.invalid")) else {
            throw HostError(message: "Conflicting cleanup records became actionable")
        }
        window?.close()
    }

    fileprivate func validateIgnoredForSelfTest(_ entry: HistoryEntry, records: [HistoryIgnoredSource]) throws {
        entries = [entry]
        applyFilter()
        table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        ignoredSources = records
        detailMode.selectedSegment = 4
        detailModeChanged()
        guard !ignoredView.isHidden, failedContent.isHidden, detailScroll.isHidden,
              entry.summary?.img.ignored == records.count, detailMode.isEnabled(forSegment: 4) else {
            throw HostError(message: "Ignored history tab mixed failures, changed counts or lost supported controls")
        }
        try ignoredView.validateForSelfTest(records)
        let originalWindow = window
        let originalContent = window?.contentView
        defer { window?.orderOut(nil) }
        for width in [1_040.0, 780.0, 1_040.0] {
            window?.setContentSize(NSSize(width: width, height: 620))
            show()
            ignoredSources = records
            detailMode.selectedSegment = 4
            detailModeChanged()
            window?.contentView?.layoutSubtreeIfNeeded()
            window?.displayIfNeeded()
            try ignoredView.validateForSelfTest(records)
            close()
            show()
            window?.contentView?.layoutSubtreeIfNeeded()
            window?.displayIfNeeded()
            guard window === originalWindow, window?.contentView === originalContent,
                  entries.map(\.id) == [entry.id], entries.first?.summary?.img.ignored == records.count else {
                throw HostError(message: "Ignored history lost its window, content or authoritative entry after reopening")
            }
            guard window?.isVisible == !isBackgroundSelfTest else {
                throw HostError(message: "Ignored history violated the requested background or interactive presentation")
            }
        }
        resetOutput()
        updateActions()
        guard ignoredSources == nil, ignoredView.isHidden else {
            throw HostError(message: "History reset retained another batch's ignored inventory")
        }
    }

    fileprivate func validateFileReasonsForSelfTest(_ entry: HistoryEntry, issues: HistoryStore.BatchIssues) throws {
        try validateFailureWorkerDetailsForSelfTest(entry, failure: issues.fileFailures[0])
        entries = [entry]
        filter.selectedSegment = 0
        applyFilter()
        table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        batchIssueResult = issues
        detailMode.selectedSegment = 2
        detailModeChanged()
        guard failedTable.numberOfRows == 2, entry.summary?.img.failed == 1,
              failureDisplayRows[0].reason.contains(HistoryFileFailure.Phase.encodeOrPublish.label),
              failureDisplayRows[0].reason.contains(localized("result.unknown")),
              failureDisplayRows[0].reason.contains(localized("history.file_failure.reason.multiple", 2)),
              failureDisplayRows[0].observations.map(\.repetitions).sorted() == [1, 2],
              failureDisplayRows[1].reason == localized("history.file_failure.not_recorded"),
              failedStatus.stringValue.contains(localized("history.file_failure.source_observations", 1, 3)) else {
            throw HostError(message: "File-linked grouping lost distinct observations or changed final failed-file counts")
        }
        let fullDetails = try failureDetailText(for: failureDisplayRows[0])
        guard fullDetails.contains("synthetic decoder failed\nno guessed root cause"),
              fullDetails.contains("synthetic metadata failure"), fullDetails.contains("decoder_failed"),
              fullDetails.contains(localized("history.file_failure.detail.format", "PNG")),
              fullDetails.contains(localized("history.file_failure.detail.format", localized("result.unknown"))),
              fullDetails.contains(localized("history.file_failure.detail.phase", HistoryFileFailure.Phase.encodeOrPublish.label)),
              fullDetails.contains(localized("history.file_failure.detail.phase", localized("result.unknown"))),
              fullDetails.contains(localized("history.file_failure.worker.title")),
              fullDetails.contains(issues.fileFailures[0].source_path),
              fullDetails.contains(issues.fileFailures[0].invocation_id) else {
            throw HostError(message: "Grouped failure details lost original diagnostics, Unicode paths or invocation identity")
        }
        failedTable.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        updateActions()
        guard selectedFailedPath == issues.fileFailures[0].source_path,
              selectedFailedURL == nil, failedCopyButton.isEnabled, !failedRevealButton.isEnabled, failedDetailsButton.isEnabled,
              (tableView(failedTable, viewFor: failedTable.tableColumns[1], row: 0) as? NSTableCellView)?.textField?.toolTip == failureDisplayRows[0].reason else {
            throw HostError(message: "Recorded reasons lost exact paths/tooltips or enabled unavailable Finder navigation")
        }
        failedSearch.stringValue = "METADATA"
        filterFailedFiles()
        guard failedPaths == [issues.fileFailures[0].source_path], failureDisplayRows[0].observations.count == 2,
              !failedCopyButton.isEnabled, !failedDetailsButton.isEnabled else {
            throw HostError(message: "Failure-reason search lost a grouped cause or retained stale actions")
        }
        failedSearch.stringValue = ""
        let original = issues.fileFailures[0]
        let cleanupOnly = HistoryFileFailure(schema_version: 1, pipeline: "img", source_path: original.source_path,
            absolute_path: original.absolute_path, message: "synthetic cleanup problem", run_id: original.run_id,
            invocation_id: original.invocation_id, reason_code: "cleanup_source_failed", failure_phase: .sourceCleanup)
        let legacyOnly = HistoryFileFailure(schema_version: 1, pipeline: "img", source_path: original.source_path,
            absolute_path: original.absolute_path, message: "synthetic legacy problem", run_id: original.run_id,
            invocation_id: original.invocation_id, reason_code: nil)
        guard Self.failureRowReason([FailureObservation(failure: cleanupOnly)])
                == HistoryFileFailure.Phase.sourceCleanup.label + " · " + cleanupOnly.userReason,
              Self.failureRowReason([FailureObservation(failure: legacyOnly)]) == legacyOnly.userReason else {
            throw HostError(message: "File issue row lost its recorded phase or invented a phase for a legacy record")
        }
        let anotherCall = HistoryFileFailure(schema_version: original.schema_version, pipeline: original.pipeline,
            source_path: original.source_path, absolute_path: original.absolute_path, message: original.message,
            run_id: original.run_id, invocation_id: "another-call", reason_code: original.reason_code)
        batchIssueResult = HistoryStore.BatchIssues(groups: [], occurrences: 0,
            fileFailures: [original, original, original, anotherCall], scannedRows: 4, start: 0, upper: 4, endSource: "snapshot_only")
        filterFailedFiles()
        guard failureDisplayRows.filter({ $0.source != nil }).count == 2,
              failedStatus.stringValue.contains(localized("history.file_failure.source_observations", 2, 4)),
              failureDisplayRows.flatMap(\.observations).map(\.repetitions).sorted() == [1, 3] else {
            throw HostError(message: "Source grouping merged different invocations or confused observations with files")
        }
        let composed = HistoryFileFailure(schema_version: 1, pipeline: "img", source_path: "/synthetic/\u{e9}.jpg",
            absolute_path: nil, message: "unknown original", run_id: "r", invocation_id: "i", reason_code: "unrecognized")
        let decomposed = HistoryFileFailure(schema_version: 1, pipeline: "img", source_path: "/synthetic/e\u{301}.jpg",
            absolute_path: nil, message: "unknown original", run_id: "r", invocation_id: "i", reason_code: "unrecognized")
        guard Set([composed, decomposed]).count == 2, Set([FailureSourceKey(composed), FailureSourceKey(decomposed)]).count == 2,
              composed.userReason == "unknown original [unrecognized]" else {
            throw HostError(message: "Source grouping normalized recorded paths or invented an unknown reason")
        }
        batchIssueResult = issues
        detailMode.selectedSegment = 0
        detailModeChanged()
        guard detail.string.contains(entry.context!.run_id!) else { throw HostError(message: "History overview lost run identity") }
    }

    fileprivate func validateCleanupIssueForSelfTest(_ entry: HistoryEntry, issues: HistoryStore.BatchIssues,
                                                       issueTitle: String, failedTitle: String) throws {
        entries = [entry]
        filter.selectedSegment = 0
        applyFilter()
        table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        batchIssueResult = issues
        detailMode.selectedSegment = 2
        detailModeChanged()
        guard entry.summary?.img.succeeded == 2, entry.summary?.img.failed == 0,
              detailMode.label(forSegment: 2) == issueTitle,
              localized("history.failed_files") == failedTitle,
              failedTable.accessibilityLabel() == issueTitle,
              failureDisplayRows.count == 1,
              HistoryFileFailure.Phase.sourceCleanup.label != "history.file_failure.phase.source_cleanup",
              failureDisplayRows[0].reason.contains(HistoryFileFailure.Phase.sourceCleanup.label),
              failureDisplayRows[0].observations.first?.failure.failure_phase == .sourceCleanup,
              let cell = tableView(failedTable, viewFor: failedTable.tableColumns[1], row: 0) as? NSTableCellView,
              cell.textField?.accessibilityLabel() == failureDisplayRows[0].reason else {
            throw HostError(message: "Cleanup issue was presented as a failed conversion or lost its phase")
        }
    }

    fileprivate func validateCleanupDoesNotExplainFailureForSelfTest(_ entry: HistoryEntry, issues: HistoryStore.BatchIssues) throws {
        entries = [entry]
        filter.selectedSegment = 0
        applyFilter()
        table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        batchIssueResult = issues
        detailMode.selectedSegment = 2
        detailModeChanged()
        guard let cleanup = issues.fileFailures.first, cleanup.failure_phase == .sourceCleanup,
              entry.summary?.img.failed == 1,
              failureDisplayRows.contains(where: { $0.path == cleanup.source_path && $0.source != nil
                  && $0.observations.first?.failure.failure_phase == .sourceCleanup }),
              failureDisplayRows.contains(where: { $0.path == cleanup.source_path && $0.source == nil
                  && $0.reason == localized("history.file_failure.failure_reason_unknown") }) else {
            throw HostError(message: "Cleanup evidence concealed an independently unrecorded file failure")
        }
    }

    fileprivate func validateFailureSequenceForSelfTest(_ entry: HistoryEntry, issues: HistoryStore.BatchIssues) throws {
        entries = [entry]
        filter.selectedSegment = 0
        applyFilter()
        table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        batchIssueResult = issues
        detailMode.selectedSegment = 2
        detailModeChanged()
        guard let row = failureDisplayRows.first(where: { $0.source?.invocationID == "synthetic-call-1" }),
              row.observations.map(\.failure.outputSequence) == [1, 2, 4],
              row.observations.map(\.lastSequence) == [3, 2, 4],
              row.observations.map(\.repetitions) == [2, 1, 1],
              failureDisplayRows.filter({ $0.source != nil }).count == 4,
              entry.summary?.img.failed == 1 else {
            throw HostError(message: "Failure details lost confirmed storage order, exact grouping or final counts")
        }
        let details = try failureDetailText(for: row)
        guard let first = details.range(of: row.observations[0].failure.message),
              let second = details.range(of: row.observations[1].failure.message),
              first.lowerBound < second.lowerBound,
              details.contains(localized("history.file_failure.detail.sequence", Int64(1), Int64(3))),
              details.contains(localized("history.file_failure.detail.related_title")),
              details.contains(localized("history.file_failure.detail.related_note")),
              details.contains(localized("history.file_failure.detail.reason_code", "synthetic_linked_reason")),
              details.contains(localized("history.file_failure.detail.phase", HistoryFileFailure.Phase.localVerification.label)),
              details.contains(localized("history.file_failure.detail.sequence", Int64(5), Int64(5))),
              !details.contains("synthetic_unrelated_reason"),
              !details.contains("synthetic_unbound_reason"),
              !details.contains("outputSequence") else {
            throw HostError(message: "Failure details reordered evidence, inferred links from ambiguous paths, or exported invented worker fields")
        }
    }

    private func validateFailureWorkerDetailsForSelfTest(_ original: HistoryEntry, failure: HistoryFileFailure) throws {
        let source = FailureSourceKey(failure)
        let arguments = ["--input", "/synthetic/routine.jpg", "line\n入力"]
        func invocation(_ id: String, run: String? = nil, pipeline: String = "img", program: String = "synthetic-worker-one") -> HistoryInvocation {
            HistoryInvocation(schema_version: 1, invocation_id: id, run_id: run ?? source.runID,
                pipeline: pipeline, state: "launch_requested", program_requested: program,
                program_path: "/synthetic/bin/" + program, arguments: arguments,
                binary: .init(scope: "observed_before_launch", bytes: 42, blake3: String(repeating: "a", count: 64), diagnostic: nil))
        }
        func observation(_ state: String, pid: UInt32 = 73, run: String? = nil, pipeline: String = "img", exit: Int32? = nil, signal: Int32? = nil) -> HistoryWorkerExecution {
            HistoryWorkerExecution(schema_version: 1, scope: "os_child_process", invocation_id: source.invocationID,
                run_id: run ?? source.runID, pipeline: pipeline, state: state, pid: pid, exit_code: exit, signal: signal)
        }
        func text(_ entry: HistoryEntry?, privacy: Bool = false, source key: FailureSourceKey? = nil) throws -> String {
            try Self.failureWorkerDetails(for: key ?? source, entry: entry, privacy: privacy).joined(separator: "\n")
        }
        var entry = original
        entry.invocationEvidenceInvalid = false
        entry.workerExecutionEvidenceInvalid = false
        entry.invocations = [invocation(source.invocationID), invocation("another-call", program: "synthetic-worker-two")]
        entry.workerExecutions = [source.invocationID: [observation("spawned"), observation("exited", exit: 7)]]
        let complete = try text(entry)
        guard complete.contains("synthetic-worker-one"), !complete.contains("synthetic-worker-two"),
              complete.contains("line\\n入力"), complete.contains(String(repeating: "a", count: 64)),
              complete.contains(localized("history.worker.execution.pid", "73")),
              complete.contains(localized("history.worker.execution.exited", "7")) else {
            throw HostError(message: "Failure worker details lost exact invocation, arguments, binary identity or process exit")
        }
        let anotherFailure = HistoryFileFailure(schema_version: failure.schema_version, pipeline: source.pipeline,
            source_path: failure.source_path, absolute_path: failure.absolute_path, message: failure.message,
            run_id: source.runID, invocation_id: "another-call", reason_code: failure.reason_code)
        let another = try text(entry, source: FailureSourceKey(anotherFailure))
        guard another.contains("synthetic-worker-two"), !another.contains("synthetic-worker-one"),
              another.contains(localized("history.worker.execution.unknown")) else {
            throw HostError(message: "Failure details borrowed the executable or process result of another invocation")
        }
        let hidden = try text(entry, privacy: true)
        guard hidden.contains(localized("history.file_failure.worker.private")),
              !hidden.contains(arguments[1]), !hidden.contains("line\\n入力"), !hidden.contains("/synthetic/bin/"),
              hidden.contains(localized("history.worker.execution.exited", "7")) else {
            throw HostError(message: "Failure worker privacy leaked routine arguments or lost the process result")
        }
        var diagnosticEntry = entry
        let diagnostic = "Cannot observe /synthetic/bin/private-worker while reading " + arguments[1]
        diagnosticEntry.invocations = [HistoryInvocation(schema_version: 1, invocation_id: source.invocationID,
            run_id: source.runID, pipeline: source.pipeline, state: "launch_requested", program_requested: "private-worker",
            program_path: "/synthetic/bin/private-worker", arguments: arguments,
            binary: .init(scope: "observed_before_launch", bytes: nil, blake3: nil, diagnostic: diagnostic))]
        let privateDiagnostic = try text(diagnosticEntry, privacy: true)
        guard !privateDiagnostic.contains(arguments[1]), !privateDiagnostic.contains("/synthetic/bin/private-worker"),
              privateDiagnostic.contains(localized("privacy.display.hidden")), try text(diagnosticEntry).contains(diagnostic) else {
            throw HostError(message: "Failure worker observation diagnostics leaked routine paths or lost retained details")
        }
        var invalidEntries: [HistoryEntry] = []
        for invocations in [[], [invocation(source.invocationID), invocation(source.invocationID)],
                            [invocation(source.invocationID, run: "wrong-run")],
                            [invocation(source.invocationID, pipeline: "vid")]] {
            var invalid = entry
            invalid.invocations = invocations
            invalidEntries.append(invalid)
        }
        var invalid = entry
        invalid.invocationEvidenceInvalid = true
        invalidEntries.append(invalid)
        for invalid in invalidEntries {
            let unavailable = try text(invalid)
            guard unavailable.contains(localized("history.file_failure.worker.unavailable")),
                  !unavailable.contains("synthetic-worker-one"), !unavailable.contains(localized("history.worker.execution.pid", "73")) else {
                throw HostError(message: "Failure details guessed an identity from missing, conflicting or mismatched invocation evidence")
            }
        }
        for observations in [[observation("exited", exit: 7)],
                             [observation("spawned"), observation("exited", pid: 74, exit: 7)],
                             [observation("spawned"), observation("exited", run: "wrong-run", exit: 7)],
                             [observation("spawned"), observation("exited", pipeline: "vid", exit: 7)]] {
            invalid = entry
            invalid.workerExecutions[source.invocationID] = observations
            let unavailable = try text(invalid)
            guard unavailable.contains(localized("history.worker.execution.invalid")),
                  !unavailable.contains(localized("history.worker.execution.exited", "7")) else {
                throw HostError(message: "Failure details displayed an unbound or conflicting process result")
            }
        }
        invalid = entry
        invalid.workerExecutionEvidenceInvalid = true
        guard try text(invalid).contains(localized("history.worker.execution.invalid")),
              try text(nil).contains(localized("history.file_failure.worker.unavailable")) else {
            throw HostError(message: "Failure details hid invalid execution evidence or invented a missing batch")
        }
        invalid.workerExecutionEvidenceInvalid = false
        invalid.workerExecutions[source.invocationID] = [observation("spawned"), observation("exited", signal: 15)]
        guard try text(invalid).contains(localized("history.worker.execution.signal", "15")) else {
            throw HostError(message: "Failure details lost the actual worker termination signal")
        }
        invalid.workerExecutions[source.invocationID] = [observation("spawned")]
        let started = try text(invalid)
        guard started.contains(localized("history.worker.execution.spawned")),
              !started.contains(localized("history.worker.execution.exited", "7")) else {
            throw HostError(message: "Failure details turned a start observation into a process exit")
        }
    }

    fileprivate func validateFailureComparisonForSelfTest(_ entry: HistoryEntry, results: [HistoryStore.BatchIssues]) throws {
        var other = HistoryEntry(id: "comparison-other", stamp: "comparison-other", audit: entry.audit, timestamp: entry.timestamp)
        other.context = entry.context
        entries = [entry, other]
        filter.selectedSegment = 0
        applyFilter()
        table.selectRowIndexes(IndexSet(integersIn: 0...1), byExtendingSelection: false)
        showSelected()
        comparisonIssues = results
        detailMode.selectedSegment = 2
        detailModeChanged()
        guard detailMode.isEnabled(forSegment: 2), failedContent.isHidden, !detailScroll.isHidden,
              !failedCopyButton.isEnabled, !failedRevealButton.isEnabled, !exportButton.isEnabled,
              detail.string.contains(localized("history.compare.failures.note")),
              detail.string.contains(entry.stamp), detail.string.contains(other.stamp),
              detail.string.contains(entry.context!.run_id!) else {
            throw HostError(message: "Native reason comparison retained single-file actions or lost its evidence scope")
        }
        table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        showSelected()
        guard comparisonIssues == nil, issueScanControl == nil, detailMode.selectedSegment == 0 else {
            throw HostError(message: "Changing selection retained the previous reason comparison")
        }
    }

    func validatePrivacyForSelfTest() throws {
        let original = preferences.object(forKey: DisplayPrivacy.preferenceKey)
        defer {
            if let original { preferences.set(original, forKey: DisplayPrivacy.preferenceKey) }
            else { preferences.removeObject(forKey: DisplayPrivacy.preferenceKey) }
        }
        let normalPath = "/synthetic/private/error_failed_[WARN].jpg"
        let problemPath = "/synthetic/problem.jpg"
        var entry = HistoryEntry(id: "privacy:0", stamp: "privacy", audit: URL(fileURLWithPath: "/synthetic/history.sqlite3"),
            timestamp: "2026-01-01T00:00:00Z")
        entry.context = HistoryContext(schema_version: 1, inputs: [normalPath], output: "/synthetic/private/output",
            backup: nil, mode: "auto", dry_run: false, in_place: false, shortest_path: false, version: "synthetic",
            retry: false, resume: false, no_resume: false, output_sequence: 0, run_id: "run-privacy")
        let media = HistoryMedia(active: true, succeeded: 1, skipped: 0, ignored: 0, failed: 1, unprocessed: 0, exit_code: 1)
        let inactive = HistoryMedia(active: false, succeeded: nil, skipped: nil, ignored: nil, failed: nil, unprocessed: nil, exit_code: nil)
        entry.summary = HistorySummary(schema_version: 1, count_scope: "processor_outcomes", img: media, vid: inactive,
            integrity: .init(state: "CLEAN", issue_count: 0), failed_files: [problemPath], skipped_files: [normalPath])
        entry.finished = HistoryFinished(schema_version: 1, outcome: "failed", error: "decoder failed: " + problemPath,
                                         output_sequence: 2, completed_with_file_errors: nil, photos_quarantine_blocked: nil)
        entry.invocations = [HistoryInvocation(schema_version: 1, invocation_id: "invocation-privacy", run_id: "run-privacy",
            pipeline: "img", state: "launch_requested", program_requested: "img", program_path: "/synthetic/bin/img",
            arguments: ["--input", normalPath], binary: .init(scope: "observed_before_launch", bytes: 1,
                blake3: String(repeating: "a", count: 64), diagnostic: nil))]
        entry.configSnapshots = [HistoryConfigSnapshot(pipeline: "img", packageVersion: "synthetic",
            values: #"{"img":{"jxl_distance":0.8},"photos":{"album_name":"private-album"}}"#, sources: "{}")]
        entries = [entry]
        applyFilter()
        table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        preferences.set(true, forKey: DisplayPrivacy.preferenceKey)
        displayPrivacyChanged()
        updateLocalization()
        let column = table.tableColumns.first { $0.identifier.rawValue == "source" }!
        let cell = tableView(table, viewFor: column, row: 0) as? NSTableCellView
        let privacyChecks: [(String, Bool)] = [
            ("source label", cell?.textField?.stringValue == localized("privacy.display.hidden")),
            ("source tooltip", cell?.textField?.toolTip == localized("privacy.display.hidden")),
            ("normal path hidden", !detail.string.contains(normalPath)),
            ("album hidden", !detail.string.contains("private-album")),
            ("problem preserved", detail.string.contains(problemPath)),
            ("numeric setting preserved", detail.string.contains("jxl_distance: 0.8")),
            ("visible copy", visibleCopyText == detail.string),
            ("visible copy label", copyButton.title == localized("privacy.display.copy_visible")),
            ("export disabled", !exportButton.isEnabled), ("reveal disabled", !revealButton.isEnabled),
            ("source evidence unchanged", entry.context?.inputs == [normalPath]),
            ("arguments unchanged", entry.invocations.first?.arguments == ["--input", normalPath]),
            ("comparison path hidden", !Self.renderComparison([entry, entry], privacy: true).contains(normalPath))]
        guard privacyChecks.allSatisfy({ $0.1 }) else {
            throw HostError(message: "History privacy invariant failed: " + privacyChecks.filter { !$0.1 }.map(\.0).joined(separator: ", ")
                + "; selected=\(selectedEntries.count), tab=\(detailMode.selectedSegment), detail=\(detail.string)")
        }
        outputPage = HistoryStore.Output(rows: [
            .init(sequence: 1, text: "[SUCCESS] " + normalPath, diagnostic: false, pipeline: "IMG", line: "[SUCCESS] " + normalPath),
            .init(sequence: 2, text: "[FAIL] " + problemPath + ": decoder failed", diagnostic: true,
                pipeline: "IMG", line: "[FAIL] " + problemPath + ": decoder failed")],
            total: 2, upper: 2, firstOrdinal: 1, issues: [])
        detailMode.selectedSegment = 1
        renderOutput()
        guard !detail.string.contains(normalPath), detail.string.contains(problemPath), visibleCopyText == detail.string else {
            throw HostError(message: "History output privacy hid a failure or copied an ordinary path")
        }
        let failure = HistoryFileFailure(schema_version: 1, pipeline: "img", source_path: problemPath, absolute_path: problemPath,
            message: "decoder failed", run_id: "run-privacy", invocation_id: "invocation-privacy", reason_code: nil)
        let failureRow = FailureDisplayRow(path: problemPath, absolutePath: problemPath, reason: "decoder failed",
            source: FailureSourceKey(failure), observations: [FailureObservation(failure: failure, repetitions: 1)])
        let privateFailureDetails = try failureDetailText(for: failureRow)
        guard privateFailureDetails.contains(problemPath), !privateFailureDetails.contains(normalPath),
              !privateFailureDetails.contains("/synthetic/bin/img"),
              privateFailureDetails.contains(localized("history.file_failure.worker.private")) else {
            throw HostError(message: "Failure detail privacy exposed the worker's routine inputs or hid the failed source")
        }
        failureDisplayRows = [FailureDisplayRow(path: problemPath, absolutePath: nil, reason: "decoder failed", source: nil, observations: [])]
        failedContent.isHidden = false
        guard visibleCopyText.contains(problemPath), !visibleCopyText.contains(normalPath) else {
            throw HostError(message: "Visible failure-list copy read a hidden summary")
        }
        preferences.set(false, forKey: DisplayPrivacy.preferenceKey)
        displayPrivacyChanged()
        let restored = tableView(table, viewFor: column, row: 0) as? NSTableCellView
        guard restored?.textField?.toolTip == normalPath, Self.render(entry).contains(normalPath),
              copyButton.title == localized("history.copy_sources"),
              try failureDetailText(for: failureRow).contains(normalPath) else {
            throw HostError(message: "History privacy changed or erased the retained original evidence")
        }
    }

    private func validateFailedRetryHistoryForSelfTest() throws {
        let source = "/synthetic/retry-source", parent = "/synthetic/retry-parent", child = "/synthetic/retry-child"
        let run = "run-retry-history"
        func event(_ prefix: String, _ value: [String: Any]) throws -> String {
            prefix + String(decoding: try JSONSerialization.data(withJSONObject: value, options: [.sortedKeys]), as: UTF8.self)
        }
        let reference: [String: Any] = ["schema_version": 1, "run_id": run, "source_directory": source,
            "parent_working_copy": parent, "child_working_copy": child, "parent_task_key": String(repeating: "a", count: 64),
            "request_key": String(repeating: "b", count: 64), "strategy": "jxl",
            "delivery_intent": ["kind": "photos", "library_path": NSNull(), "naming_policy": "[null,null,true]"]]
        var reused = reference
        for key in ["newly_processed", "newly_delivered", "newly_saved_bytes"] { reused[key] = 0 }
        let context: [String: Any] = ["schema_version": 1, "run_id": run, "inputs": [source], "output": NSNull(), "backup": NSNull(),
            "mode": "fast-img", "dry_run": false, "in_place": false, "shortest_path": true, "output_sequence": 0]
        let invocation: [String: Any] = ["schema_version": 1, "run_id": run, "invocation_id": "retry-call", "pipeline": "img",
            "state": "launch_requested", "program_requested": "img", "program_path": "/synthetic/img",
            "arguments": ["fast-img", source, "--retry-failed", "--strategy", "jxl"],
            "binary": ["scope": "observed_before_launch", "bytes": 1, "blake3": String(repeating: "c", count: 64), "diagnostic": NSNull()]]
        let zero: [String: Any] = ["active": true, "succeeded": 0, "skipped": 0, "ignored": 0, "failed": 0, "unprocessed": 0, "exit_code": 0]
        let inactive: [String: Any] = ["active": false, "succeeded": NSNull(), "skipped": NSNull(), "ignored": NSNull(), "failed": NSNull(), "unprocessed": NSNull(), "exit_code": NSNull()]
        var summary: [String: Any] = ["schema_version": 1, "run_id": run, "count_scope": "processor_outcomes", "img": zero, "vid": inactive,
            "integrity": ["state": NSNull(), "issue_count": NSNull()], "failed_files": [], "skipped_files": []]
        var before = [try event("MFB_HISTORY_CONTEXT=", context),
            try event(FastImgRetryReference.historyRequestPrefix, reference), try event("MFB_HISTORY_INVOCATION=", invocation)]
        for state in ["spawned", "exited"] {
            before.append(try event("MFB_HISTORY_WORKER_EXECUTION=", ["schema_version": 1, "run_id": run,
                "scope": "os_child_process", "invocation_id": "retry-call", "pipeline": "img", "state": state,
                "pid": 1234, "exit_code": state == "exited" ? 0 : NSNull(), "signal": NSNull()]))
        }
        let finishedValue: [String: Any] = ["schema_version": 1, "run_id": run, "outcome": "completed",
            "error": NSNull(), "output_sequence": 0]
        let finished = try event("MFB_HISTORY_FINISHED=", finishedValue)
        func parse(_ events: [String]) throws -> HistoryEntry {
            let lines = try events.map { value in
                String(decoding: try JSONSerialization.data(withJSONObject: ["ts": "2026-10-31T00:00:00Z", "event": value]), as: UTF8.self)
            }.joined(separator: "\n")
            guard let entry = HistoryStore.parse(data: Data(lines.utf8), stamp: "retry", audit: URL(fileURLWithPath: "/synthetic/history.sqlite3")).entries.first
            else { throw HostError(message: "Retry history fixture has no entry") }
            return entry
        }
        let reuseEvent = try event(FastImgRetryReference.historyReusedPrefix, reused)
        let entry = try parse(before + [reuseEvent, try event("MFB_HISTORY_SUMMARY=", summary), finished])
        let reuseChecks: [(String, Bool)] = [
            ("valid retained reference", entry.hasValidRetryReuse),
            ("reuse status", entry.statusKey == "retry.reused.title"),
            ("no invented attention", !entry.needsAttention),
            ("no automatic recursive retry", entry.failedRetrySelection == nil),
            ("no unknown failure", !Self.render(entry).contains(localized("result.unknown"))),
            ("private routine paths", !Self.render(entry, privacy: true).contains("/synthetic/retry")),
            ("zero new work", Self.render(entry).contains(localized("retry.reused.counts"))),
            ("no fresh delivery proof", entry.fastDeliveries.isEmpty)]
        guard reuseChecks.allSatisfy({ $0.1 }) else {
            throw HostError(message: "History retry reuse invariant failed: "
                + reuseChecks.filter { !$0.1 }.map(\.0).joined(separator: ", ")
                + "; issues=\(entry.issues), contradictory=\(entry.contradictoryFields.sorted())")
        }
        var missingFinalCursor = finishedValue
        missingFinalCursor.removeValue(forKey: "output_sequence")
        let incomplete = try parse(before + [reuseEvent, try event("MFB_HISTORY_SUMMARY=", summary),
            try event("MFB_HISTORY_FINISHED=", missingFinalCursor)])
        guard !incomplete.hasValidRetryReuse, incomplete.finished == nil,
              incomplete.contradictoryFields.contains("finished") else {
            throw HostError(message: "History accepted reuse without the required terminal output cursor")
        }
        var changed = reused; changed["newly_saved_bytes"] = 1
        let invalid = try parse(before + [try event(FastImgRetryReference.historyReusedPrefix, changed), try event("MFB_HISTORY_SUMMARY=", summary), finished])
        guard invalid.failedRetryInvalid, !invalid.hasValidRetryReuse else { throw HostError(message: "History accepted invented new reuse savings") }
        let duplicate = try parse(before + [reuseEvent, reuseEvent, try event("MFB_HISTORY_SUMMARY=", summary), finished])
        guard duplicate.failedRetryInvalid, !duplicate.hasValidRetryReuse else { throw HostError(message: "History accepted duplicated reuse authority") }
        var nonzero = zero; nonzero["succeeded"] = 1; summary["img"] = nonzero
        guard !(try parse(before + [reuseEvent, try event("MFB_HISTORY_SUMMARY=", summary), finished])).hasValidRetryReuse
        else { throw HostError(message: "History counted old results as newly processed media") }

        let selectedInput = source + "/only-failed.jpeg"
        let beforeSnapshot: [String: Any] = ["snapshot_blake3": String(repeating: "d", count: 64), "revision": 4,
            "manifest_blake3": String(repeating: "e", count: 64), "task_key": String(repeating: "f", count: 64)]
        var finalReference = reference
        finalReference["input_path"] = selectedInput
        finalReference["child_snapshot_before"] = beforeSnapshot
        let evidence: [String: Any] = ["schema": 1, "task_key": String(repeating: "f", count: 64),
            "request_key": String(repeating: "b", count: 64), "manifest_blake3": String(repeating: "e", count: 64),
            "verified_snapshot_blake3": String(repeating: "d", count: 64), "verified_revision": 4,
            "verified_stage": "gate3_passed", "verified_tier2_in_progress": false, "verified_error": NSNull(),
            "source_root_observation": "not_found", "verified_output_count": 2, "verified_primary_photos_count": 2,
            "verified_original_photos_count": 0, "observed_at": "2026-10-31T01:02:03.123Z"]
        var finalReceipt = finalReference
        for key in ["newly_processed", "newly_delivered", "newly_saved_bytes"] { finalReceipt[key] = 0 }
        finalReceipt["evidence"] = evidence
        var finalContext = context; finalContext["inputs"] = [selectedInput]
        var finalInvocation = invocation
        finalInvocation["arguments"] = ["fast-img", selectedInput, "--retry", "--output", child, "--strategy", "jxl"]
        let finalBefore = [try event("MFB_HISTORY_CONTEXT=", finalContext),
            try event(FastImgRetryReference.historyRequestPrefix, finalReference),
            try event("MFB_HISTORY_INVOCATION=", finalInvocation)] + Array(before.dropFirst(3))
        var finalSummary = summary; finalSummary["img"] = zero
        let finalTail = [try event("MFB_HISTORY_SUMMARY=", finalSummary), finished]
        let finalEvent = try event(FastImgRetryReference.historyFinalizedPrefix, finalReceipt)
        let finalized = try parse(finalBefore + [finalEvent] + finalTail)
        let finalChecks: [(String, Bool)] = [
            ("separate finalization", finalized.hasValidRetryFinalization && !finalized.hasValidRetryReuse),
            ("neutral finalization", finalized.statusKey == "retry.finalized.title" && !finalized.needsAttention),
            ("no old success counts", finalized.succeededLabel == "0"),
            ("no old space savings", finalized.sizeOutcome == localized("retry.finalized.counts")),
            ("actual reverification", Self.render(finalized).contains(localized("retry.finalized.checked", "2", "2", "0"))),
            ("observed absence", Self.render(finalized).contains(localized("retry.finalized.source_absent"))),
            ("private paths", !Self.render(finalized, privacy: true).contains("/synthetic/retry")),
            ("no new delivery", finalized.fastDeliveries.isEmpty && finalized.failedRetrySelection == nil)]
        guard finalChecks.allSatisfy({ $0.1 }) else {
            throw HostError(message: "History finish-only invariant failed: "
                + finalChecks.filter { !$0.1 }.map(\.0).joined(separator: ", "))
        }
        let evidenceMutations: [(String, Any)] = [("verified_revision", 5), ("task_key", String(repeating: "a", count: 64)),
            ("manifest_blake3", String(repeating: "a", count: 64)), ("verified_snapshot_blake3", String(repeating: "a", count: 64)),
            ("source_root_observation", "removed_by_mfb"), ("verified_stage", "aborted"), ("observed_at", "yesterday"),
            ("verified_primary_photos_count", 1)]
        for (key, value) in evidenceMutations {
            var alteredEvidence = evidence; alteredEvidence[key] = value
            var altered = finalReceipt; altered["evidence"] = alteredEvidence
            let invalidFinal = try parse(finalBefore + [try event(FastImgRetryReference.historyFinalizedPrefix, altered)] + finalTail)
            guard invalidFinal.failedRetryInvalid, !invalidFinal.hasValidRetryFinalization
            else { throw HostError(message: "History accepted mismatched finish-only evidence: \(key)") }
        }
        var noBefore = finalReceipt; noBefore["child_snapshot_before"] = NSNull()
        var newSavings = finalReceipt; newSavings["newly_saved_bytes"] = 1
        var unknownField = finalReceipt; unknownField["unverified"] = true
        for altered in [noBefore, newSavings, unknownField] {
            guard !(try parse(finalBefore + [try event(FastImgRetryReference.historyFinalizedPrefix, altered)] + finalTail)).hasValidRetryFinalization
            else { throw HostError(message: "History accepted incomplete or invented finish-only work") }
        }
        let rawOnly = try parse(finalBefore + [try event("MFB_FAST_IMG_RETRY_FINALIZED=", finalReceipt)] + finalTail)
        let missingExit = try parse(Array(finalBefore.dropLast()) + [finalEvent] + finalTail)
        let mixed = try parse(finalBefore + [finalEvent, finalEvent] + finalTail)
        guard !rawOnly.hasValidRetryFinalization, !missingExit.hasValidRetryFinalization,
              mixed.failedRetryInvalid, !mixed.hasValidRetryFinalization else {
            throw HostError(message: "History accepted raw, incomplete lifecycle or duplicated finish-only authority")
        }
        var noCursorContext = finalContext; noCursorContext.removeValue(forKey: "output_sequence")
        var noCursorFinish = finishedValue; noCursorFinish.removeValue(forKey: "output_sequence")
        let noCursorBefore = [try event("MFB_HISTORY_CONTEXT=", noCursorContext)] + Array(finalBefore.dropFirst())
        let missingBothCursors = try parse(noCursorBefore + [finalEvent, try event("MFB_HISTORY_SUMMARY=", finalSummary),
            try event("MFB_HISTORY_FINISHED=", noCursorFinish)])
        guard !missingBothCursors.hasValidRetryFinalization else {
            throw HostError(message: "History accepted finish-only confirmation without either output boundary")
        }
        var oldNoCursorContext = context; oldNoCursorContext.removeValue(forKey: "output_sequence")
        let oldNoCursorBefore = [try event("MFB_HISTORY_CONTEXT=", oldNoCursorContext)] + Array(before.dropFirst())
        let reuseWithoutBoundaries = try parse(oldNoCursorBefore + [reuseEvent, try event("MFB_HISTORY_SUMMARY=", finalSummary),
            try event("MFB_HISTORY_FINISHED=", noCursorFinish)])
        guard !reuseWithoutBoundaries.hasValidRetryReuse else {
            throw HostError(message: "History accepted an old retry reference without its output boundaries")
        }
        let oldSingleFile = try parse([try event("MFB_HISTORY_CONTEXT=", finalContext)] + Array(before.dropFirst()) + [reuseEvent] + finalTail)
        guard oldSingleFile.failedRetryInvalid, !oldSingleFile.hasValidRetryReuse
        else { throw HostError(message: "History guessed a missing single-file scope from an old source-directory reference") }
    }

    func validateForSelfTest() throws {
        try validateRefreshCoalescingForSelfTest()
        try validateFailedRetryHistoryForSelfTest()
        let syntheticRemoval = NSAlert()
        let confirmRemoval = syntheticRemoval.addButton(withTitle: localized("history.remove.confirm"))
        let savedRemovalAvailability = canExecuteRemoval
        removalAlert = syntheticRemoval
        canExecuteRemoval = { false }
        refreshRemovalAvailability()
        let removalBlocked = !confirmRemoval.isEnabled
            && syntheticRemoval.informativeText.contains(localized("history.remove.media_busy"))
        canExecuteRemoval = { true }
        refreshRemovalAvailability()
        let removalRestored = confirmRemoval.isEnabled
            && syntheticRemoval.informativeText.contains(localized("history.remove.blocks_media"))
        canExecuteRemoval = savedRemovalAvailability
        removalAlert = nil
        guard removalBlocked, removalRestored else {
            throw HostError(message: "History removal preview did not reflect media processing availability")
        }
        let savedRetryAction = onRetryFailed
        onRetryFailed = { _ in }
        defer { onRetryFailed = savedRetryAction }
        let resultCell = HistoryResultCell()
        let resultLabel = NSTextField(labelWithString: "synthetic partial success")
        resultCell.addSubview(resultLabel)
        resultCell.textField = resultLabel
        resultCell.resultColor = .systemOrange
        resultCell.backgroundStyle = .emphasized
        guard resultCell.textField?.textColor == .labelColor else {
            throw HostError(message: "Selected history result retained a low-contrast custom color")
        }
        resultCell.backgroundStyle = .normal
        guard resultCell.textField?.textColor == .systemOrange else {
            throw HostError(message: "Unselected history result lost its semantic color")
        }
        guard let content = window?.contentView else { throw HostError(message: "Missing history content view") }
        content.layoutSubtreeIfNeeded()
        configureInitialDivider()
        guard split.arrangedSubviews.count == 2 else {
            throw HostError(message: "History split controller did not load both columns")
        }
        guard split.arrangedSubviews[1].frame.width >= 350 else {
            throw HostError(message: "History initial widths: total=\(split.bounds.width) list=\(split.arrangedSubviews[0].frame.width) detail=\(split.arrangedSubviews[1].frame.width)")
        }
        guard let listScroll = table.enclosingScrollView,
              table.rect(ofColumn: 4).maxX <= listScroll.contentSize.width + 1 else {
            throw HostError(message: "History initial columns did not fit the list viewport")
        }
        guard window?.initialFirstResponder === search, status.maximumNumberOfLines == 2,
              status.lineBreakMode == .byWordWrapping,
              removeButton.superview === cleanupButton.superview,
              removeButton.superview !== logButton.superview,
              logButton.bounds.width <= logButton.intrinsicContentSize.width + 1,
              let removalRow = removeButton.superview,
              abs(removeButton.frame.maxX - removalRow.bounds.maxX) <= 1 else {
            throw HostError(message: "History status or action layout regressed")
        }
        generation = UUID()
        entries = []
        applyFilter()
        guard !emptyState.isHidden, emptyTitle.stringValue == localized("history.empty"),
              !table.usesAlternatingRowBackgroundColors else {
            throw HostError(message: "History empty state is missing or renders empty striped rows")
        }
        loadIssues = ["Synthetic read failure"]
        applyFilter()
        guard emptyTitle.stringValue == localized("history.read_issues"),
              emptyHint.stringValue == localized("history.empty.read_hint") else {
            throw HostError(message: "History read failure was presented as an empty successful read")
        }
        loadIssues = []
        applyFilter()
        guard table.tableColumns.count == 5, search.delegate != nil, detail.isEditable == false,
              split.arrangedSubviews.count == 2, copyButton.isEnabled == false,
              logButton.isEnabled == false, revealButton.isEnabled == false, !cleanupButton.isEnabled, table.numberOfRows == 0,
              detailMode.segmentCount == 5, !detailMode.isEnabled(forSegment: 2), !detailMode.isEnabled(forSegment: 3),
              !detailMode.isEnabled(forSegment: 4), ignoredView.isHidden,
               failedContent.isHidden, !failedCopyButton.isEnabled, !failedRevealButton.isEnabled,
               table.allowsMultipleSelection, table.allowsEmptySelection,
               window?.styleMask.contains(.resizable) == true else {
            throw HostError(message: "History native controls or selection state regressed")
        }
        let synthetic = HistoryEntry(id: "synthetic:0", stamp: "synthetic", audit: URL(fileURLWithPath: "/synthetic/audit"),
                                     timestamp: "synthetic", legacy: true)
        entries = [synthetic]
        applyFilter()
        guard emptyState.isHidden else { throw HostError(message: "History empty state covered recorded batches") }
        search.stringValue = "synthetic-no-match"
        applyFilter()
        guard !emptyState.isHidden, emptyTitle.stringValue == localized("history.no_match") else {
            throw HostError(message: "History search with no matches lost its recovery hint")
        }
        search.stringValue = ""
        applyFilter()
        table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        showSelected()
        guard table.numberOfRows == 1, revealButton.isEnabled, !copyButton.isEnabled, !logButton.isEnabled else {
            throw HostError(message: "History selection actions invented missing paths")
        }
        detailMode.selectedSegment = 2
        detailModeChanged()
        guard failedPaths.isEmpty, failedStatus.stringValue.contains(localized("history.failed_files.empty")),
              selected?.summary == nil, !failedCopyButton.isEnabled, !failedRevealButton.isEnabled else {
            throw HostError(message: "Missing failure-path evidence became actionable or proved zero failures")
        }
        detailMode.selectedSegment = 0
        detailModeChanged()
        search.stringValue = "absent synthetic search"
        applyFilter()
        guard table.numberOfRows == 0, !revealButton.isEnabled else {
            throw HostError(message: "History search retained a stale selected action")
        }
        search.stringValue = ""
        filter.selectedSegment = 1
        applyFilter()
        guard table.numberOfRows == 1 else { throw HostError(message: "Legacy history disappeared from attention filter") }
        let other = HistoryEntry(id: "synthetic:1", stamp: "second synthetic", audit: synthetic.audit,
                                 timestamp: "synthetic", legacy: true)
        let third = HistoryEntry(id: "synthetic:2", stamp: "third synthetic", audit: synthetic.audit,
                                 timestamp: "synthetic", legacy: true)
        entries = [synthetic, other, third]
        applyFilter()
        table.selectRowIndexes(IndexSet(integersIn: 0...1), byExtendingSelection: false)
        showSelected()
        guard selected == nil, selectedEntries.count == 2, !logButton.isEnabled, !revealButton.isEnabled, !cleanupButton.isEnabled,
              !detailMode.isEnabled(forSegment: 1), !detailMode.isEnabled(forSegment: 2), !detailMode.isEnabled(forSegment: 3),
              !olderButton.isEnabled, !newerButton.isEnabled,
              !outputFilter.isEnabled, detail.string.contains(localized("history.compare")),
              detail.string.contains(other.stamp) else { throw HostError(message: "History comparison retained single-run actions") }
        let selectedIDs = Set(selectedEntries.map(\.id))
        entries.reverse()
        applyFilter()
        guard Set(selectedEntries.map(\.id)) == selectedIDs else { throw HostError(message: "History filtering compared different run identities") }
        search.stringValue = other.stamp
        applyFilter()
        guard selected?.id == other.id else { throw HostError(message: "History filtering lost the remaining selected run") }
        search.stringValue = ""
        applyFilter()
        table.selectRowIndexes(IndexSet(integersIn: 0...2), byExtendingSelection: false)
        showSelected()
        guard detail.string == localized("history.selection.count", 3), selected == nil else {
            throw HostError(message: "History compared an ambiguous selection")
        }
        table.deselectAll(nil)
        showSelected()
        applyFilter()
        guard selectedEntries.isEmpty, !logButton.isEnabled, !copyButton.isEnabled, !revealButton.isEnabled else {
            throw HostError(message: "Cleared history selection silently selected another batch")
        }
        let temporary = FileManager.default.temporaryDirectory.appendingPathComponent("mfb-history-files-" + UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: temporary, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: temporary) }
        let existing = temporary.appendingPathComponent("synthetic retained.txt")
        let missing = temporary.appendingPathComponent("synthetic missing.txt")
        try Data().write(to: existing)
        var fileEntry = synthetic
        fileEntry.summary = HistorySummary(schema_version: 1, count_scope: "processor_outcomes",
            img: HistoryMedia(active: true, succeeded: 1, skipped: 0, ignored: 0, failed: 2, unprocessed: 0, exit_code: 1),
            vid: HistoryMedia(active: false, succeeded: nil, skipped: nil, ignored: nil, failed: nil, unprocessed: nil, exit_code: nil),
            integrity: HistorySummary.Integrity(state: nil, issue_count: nil),
            failed_files: [existing.path, missing.path, "relative/synthetic.txt"], skipped_files: [])
        entries = [fileEntry]
        applyFilter()
        table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        detailMode.selectedSegment = 2
        detailModeChanged()
        guard !failedContent.isHidden, detailScroll.isHidden, failedTable.numberOfRows == 3,
              selected?.summary?.img.failed == 2, !failedCopyButton.isEnabled, !failedRevealButton.isEnabled else {
            throw HostError(message: "Recorded failure paths invented counts or selected actions")
        }
        failedTable.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        updateActions()
        guard selectedFailedPath == existing.path, selectedFailedURL?.path == existing.path,
              failedCopyButton.isEnabled, failedRevealButton.isEnabled,
              !failedStatus.stringValue.contains(localized("history.failed_files.unavailable")) else {
            throw HostError(message: "Recorded existing path was not exactly selectable")
        }
        for row in [1, 2] {
            failedTable.selectRowIndexes(IndexSet(integer: row), byExtendingSelection: false)
            updateActions()
            guard failedCopyButton.isEnabled, !failedRevealButton.isEnabled, selectedFailedURL == nil else {
                throw HostError(message: "Missing or relative failure path enabled Finder navigation")
            }
            let messageShown = failedStatus.stringValue.contains(localized("history.failed_files.unavailable"))
            guard messageShown == (row == 1), failedStatus.accessibilityLabel() == failedStatus.stringValue else {
                throw HostError(message: "Missing absolute path did not expose its unavailable status accessibly")
            }
        }
        failedTable.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        updateActions()
        let renamed = temporary.appendingPathComponent("synthetic renamed.txt")
        try FileManager.default.moveItem(at: existing, to: renamed)
        guard selectedFailedURL == nil else { throw HostError(message: "Renamed source was guessed at a new path") }
        revealFailedPath()
        guard !failedRevealButton.isEnabled, failedStatus.stringValue.contains(localized("history.failed_files.unavailable")),
              failedStatus.accessibilityLabel() == failedStatus.stringValue else {
            throw HostError(message: "Renamed source did not report its unavailable recorded path")
        }
        try FileManager.default.moveItem(at: renamed, to: existing)
        failedSearch.stringValue = "RETAINED"
        filterFailedFiles()
        guard failedPaths == [existing.path], !failedCopyButton.isEnabled,
              failedStatus.stringValue.contains(localized("history.failed_files.range", 1, 1, 3)) else {
            throw HostError(message: "Failure path search changed totals or retained stale actions")
        }
        let bounded = Self.failureRows(Array(repeating: existing.path, count: HistoryStore.maximumOutputLines + 1), query: "")
        let oversized = Self.failureRows([String(repeating: "x", count: HistoryStore.maximumOutputBytes + 1), existing.path], query: "")
        guard bounded.matches == HistoryStore.maximumOutputLines + 1, bounded.paths.count == HistoryStore.maximumOutputLines,
              oversized.matches == 2, oversized.paths == [existing.path] else {
            throw HostError(message: "Failure path bounds lost matching totals or exact paths")
        }
        entries = [fileEntry, other]
        applyFilter()
        table.selectRowIndexes(IndexSet(integersIn: 0...1), byExtendingSelection: false)
        showSelected()
        guard failedContent.isHidden, failedPaths.isEmpty, !failedCopyButton.isEnabled, !failedRevealButton.isEnabled else {
            throw HostError(message: "Comparison retained prior failure-file navigation")
        }
        let original = window!.frame
        window?.setContentSize(NSSize(width: 780, height: 440))
        content.layoutSubtreeIfNeeded()
        guard search.frame.width >= 150, split.frame.height >= 230,
              split.frame.maxX <= content.bounds.maxX else {
            throw HostError(message: "History controls clipped at minimum size")
        }
        for button in [logButton, cleanupButton, exportButton, retryFailedButton, revealButton, copyButton, removeButton] where !button.isHidden {
            let rect = button.convert(button.bounds, to: content)
            guard button.imagePosition == .imageLeading, !button.title.isEmpty,
                  button.frame.width + 1 >= button.intrinsicContentSize.width,
                  rect.minX >= 0, rect.maxX <= content.bounds.maxX + 1,
                  rect.minY >= 0, rect.maxY <= content.bounds.maxY + 1 else {
                throw HostError(message: "History action label clipped at minimum size: \(button.title) \(rect)")
            }
        }
        let detailBounds = split.arrangedSubviews[1].bounds
        for control in [detailMode, outputFilter, olderButton, newerButton] as [NSView] {
            let rect = control.convert(control.bounds, to: split.arrangedSubviews[1])
            guard rect.minX >= -1, rect.maxX <= detailBounds.maxX + 1,
                  rect.minY >= -1, rect.maxY <= detailBounds.maxY + 1 else {
                throw HostError(message: "History output toolbar clipped at minimum size")
            }
        }
        table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        detailMode.selectedSegment = 2
        detailModeChanged()
        content.layoutSubtreeIfNeeded()
        for control in [detailMode, failedSearch, failedDetailsButton, failedCopyButton, failedRevealButton, failedStatus, failedContent] as [NSView] {
            let rect = control.convert(control.alignmentRect(forFrame: control.bounds), to: split.arrangedSubviews[1])
            let bounds = split.arrangedSubviews[1].bounds
            guard rect.minX >= -1, rect.maxX <= bounds.maxX + 1,
                  rect.minY >= -1, rect.maxY <= bounds.maxY + 1 else {
                throw HostError(message: "History failure-file controls clipped at minimum size: \(type(of: control)) \(rect), pane \(split.arrangedSubviews[1].bounds)")
            }
        }
        table.deselectAll(nil)
        showSelected()
        window?.setFrame(original, display: false)

        filter.selectedSegment = 0
        showRemovalFixture()
        table.selectRowIndexes(IndexSet(integersIn: 0...1), byExtendingSelection: false)
        showSelected()
        let request = try HistoryRemovalRequest(entries: selectedEntries, directory: directory)
        let preview = try HistoryRemovalPreview.decode(removalQuery(request, directory), request: request, directory: directory)
        guard removeButton.isEnabled, !selectionHint.isHidden,
              removeButton.title == localized("history.remove.selected_count", 2),
              preview.runs?.map(\.run_id) == ["fixture-run-one", "fixture-run-two"] else {
            throw HostError(message: "History multi-selection did not reach one deletion preview")
        }
        table.selectRowIndexes(IndexSet(integersIn: 0...2), byExtendingSelection: false)
        showSelected()
        guard removeButton.isEnabled, !selectionHint.isHidden,
              removeButton.title == localized("history.force.title"),
              selectionHint.stringValue.contains(localized("history.force.selection")),
              removalRequest(for: selectedEntries)?.force_sessions?.count == 3 else {
            throw HostError(message: "Mixed History selection did not identify whole-session forced removal")
        }

        let root = "/synthetic/source"
        let hash = String(repeating: "a", count: 64)
        for index in 0...1 {
            entries[index].context = HistoryContext(schema_version: 1, inputs: [root], output: nil,
                backup: nil, mode: "fast-img", dry_run: false, in_place: false, shortest_path: false,
                version: "0.12.0", retry: nil, resume: nil, no_resume: nil, output_sequence: 0, run_id: "repeat-\(index)")
            entries[index].sourceSet = HistorySourceSet(schema_version: 1, source_root: root, file_count: 2, content_blake3: hash)
        }
        entries[1].sourceSet = HistorySourceSet(schema_version: 1, source_root: root, file_count: 2,
                                               content_blake3: String(repeating: "b", count: 64))
        applyFilter()
        guard groups.isEmpty, displayed.count == 3 else {
            throw HostError(message: "History grouped equal counts with different content hashes")
        }
        entries[1].sourceSet = entries[0].sourceSet
        applyFilter()
        table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        showSelected()
        guard groups.count == 1, displayed.count == 2, selectedEntries.isEmpty,
              !removeButton.isEnabled, detail.string.contains(localized("history.group.summary", 2, 2)) else {
            throw HostError(message: "History group exposed a hidden run as selected")
        }
        groupRepeated.state = .off
        applyFilter()
        guard groups.isEmpty, displayed.count == 3, selectedEntries.isEmpty else {
            throw HostError(message: "Expanding a History group implicitly selected a run")
        }
    }

    private func validateRefreshCoalescingForSelfTest() throws {
        let first = URL(fileURLWithPath: "/synthetic/history-a")
        let middle = URL(fileURLWithPath: "/synthetic/history-b")
        let latest = URL(fileURLWithPath: "/synthetic/history-c")
        let reopened = URL(fileURLWithPath: "/synthetic/history-d")
        let panel = ProcessingHistoryPanel(directory: first, preferences: preferences)
        let lock = NSLock()
        var started: [URL] = []
        let released = DispatchSemaphore(value: 0)
        defer { for _ in 0..<4 { released.signal() } }
        panel.historyQuery = { source, _ in
            lock.lock(); started.append(source); lock.unlock()
            released.wait()
            if source == first { throw HostError(message: "Synthetic superseded load failure") }
            return HistoryStore.Result(entries: [], issues: [source.path], limited: false)
        }
        func observed() -> [URL] {
            lock.lock(); defer { lock.unlock() }
            return started
        }
        func awaitResult(_ condition: () -> Bool) throws {
            let deadline = Date().addingTimeInterval(5)
            while !condition(), Date() < deadline { RunLoop.current.run(until: Date().addingTimeInterval(0.01)) }
            guard condition() else { throw HostError(message: "Synthetic history refresh did not drain") }
        }
        panel.removalBusy = true
        panel.refresh(directory: first)
        guard panel.loadingDirectory == nil, observed().isEmpty else {
            throw HostError(message: "History refresh ran during removal")
        }
        panel.removalBusy = false
        panel.refresh(directory: first)
        try awaitResult { observed().count == 1 }
        for _ in 0..<100 { panel.refresh(directory: first) }
        panel.refresh(directory: middle)
        panel.refresh(directory: first)
        guard panel.pendingRefreshDirectory == nil else { throw HostError(message: "Returning to the active history directory left a stale request") }
        panel.refresh(directory: middle)
        panel.refresh(directory: latest)
        guard observed() == [first], panel.loadingDirectory == first, panel.pendingRefreshDirectory == latest else {
            throw HostError(message: "Repeated history requests started overlapping scans")
        }
        released.signal()
        try awaitResult { observed().count == 2 }
        guard observed() == [first, latest], panel.directory == latest else {
            throw HostError(message: "History did not retain only the latest requested directory")
        }
        panel.refresh(directory: reopened)
        panel.windowWillClose(Notification(name: NSWindow.willCloseNotification, object: panel.window))
        released.signal()
        try awaitResult { panel.loadingDirectory == nil }
        guard observed().count == 2, panel.pendingRefreshDirectory == nil,
              panel.loadIssues == [latest.path], panel.refreshButton.isEnabled else {
            throw HostError(message: "Closing history started queued scans or applied a superseded failure")
        }
        panel.refresh(directory: reopened)
        try awaitResult { observed().count == 3 }
        released.signal()
        try awaitResult { panel.loadingDirectory == nil }
        guard observed() == [first, latest, reopened], panel.loadIssues == [reopened.path] else {
            throw HostError(message: "History could not refresh after reopening")
        }
    }

    func validateDatabaseLoadForSelfTest(expectedStatuses: [String]) throws {
        refresh(directory: directory)
        let deadline = Date().addingTimeInterval(5)
        while !refreshButton.isEnabled, Date() < deadline {
            RunLoop.current.run(until: Date().addingTimeInterval(0.01))
        }
        guard refreshButton.isEnabled, entries.map(\.statusKey).sorted() == expectedStatuses.sorted(),
              table.numberOfRows == expectedStatuses.count, selected?.audit.lastPathComponent == "history.sqlite3",
              revealButton.isEnabled, detail.string.contains("history.sqlite3") else {
            throw HostError(message: "History panel did not load database records: \(status.stringValue)")
        }
        if displayed.count >= 2 {
            table.selectRowIndexes(IndexSet(integersIn: 0...1), byExtendingSelection: false)
            showSelected()
            let selectedIDs = Set(selectedEntries.map(\.id))
            refresh(directory: directory)
            let refreshDeadline = Date().addingTimeInterval(5)
            while !refreshButton.isEnabled, Date() < refreshDeadline {
                RunLoop.current.run(until: Date().addingTimeInterval(0.01))
            }
            guard refreshButton.isEnabled, Set(selectedEntries.map(\.id)) == selectedIDs, selected == nil,
                  !logButton.isEnabled, detail.string.contains(localized("history.compare")) else {
                throw HostError(message: "History refresh lost or replaced the compared batches")
            }
        }
        filter.selectedSegment = 1
        applyFilter()
        guard displayed.allSatisfy(\.needsAttention), displayed.count == entries.filter(\.needsAttention).count else {
            throw HostError(message: "Database history attention filter lost counted states")
        }
    }

    func validateOutputForSelfTest() throws {
        entries = try HistoryStore.load(directory: directory).entries.filter { $0.stamp == "output" }
            .sorted { ($0.context?.output_sequence ?? -1) < ($1.context?.output_sequence ?? -1) }
        applyFilter()
        guard entries.count == 2, logButton.isEnabled, exportButton.isEnabled else { throw HostError(message: "Stored output or diagnostic export action is unavailable") }
        let oldExportGeneration = exportGeneration
        exportBusy = true
        refreshButton.isEnabled = false
        updateActions()
        guard !exportButton.isEnabled, !table.isEnabled, !copyButton.isEnabled else {
            throw HostError(message: "Diagnostic export did not disable conflicting actions")
        }
        windowWillClose(Notification(name: NSWindow.willCloseNotification, object: window))
        guard !exportBusy, exportGeneration != oldExportGeneration, exportButton.isEnabled else {
            throw HostError(message: "Closing history did not cancel diagnostic publication or restore its controls")
        }
        openLog()
        let deadline = Date().addingTimeInterval(5)
        while !logButton.isEnabled, Date() < deadline { RunLoop.current.run(until: Date().addingTimeInterval(0.01)) }
        guard logButton.isEnabled, detail.string.contains("synthetic first failure"), !detail.string.contains("synthetic next run") else {
            throw HostError(message: "History output action did not display the selected batch")
        }
        openLog()
        table.selectRowIndexes(IndexSet(integer: 1), byExtendingSelection: false)
        showSelected()
        RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        guard !detail.string.contains("synthetic first failure") else { throw HostError(message: "Stale output replaced a new selection") }
        openLog()
        let nextDeadline = Date().addingTimeInterval(5)
        while !logButton.isEnabled, Date() < nextDeadline { RunLoop.current.run(until: Date().addingTimeInterval(0.01)) }
        guard logButton.isEnabled, detail.string.contains("synthetic next run 1002"), !detail.string.contains("synthetic first failure") else {
            throw HostError(message: "History output action lost its bounded latest records")
        }
        detailMode.selectedSegment = 0
        detailModeChanged()
        guard status.stringValue == localized("history.shown", displayed.count, entries.count) else {
            throw HostError(message: "Summary retained output-page status")
        }
        detailMode.selectedSegment = 1
        detailModeChanged()
        let invalid = HistoryEntry(id: selected!.id, stamp: "output", audit: directory.appendingPathComponent("absent/history.sqlite3"),
                                   timestamp: "synthetic", context: selected!.context)
        loadOutput(entry: invalid)
        let errorDeadline = Date().addingTimeInterval(5)
        while outputLoading, Date() < errorDeadline { RunLoop.current.run(until: Date().addingTimeInterval(0.01)) }
        guard outputPage == nil, !olderButton.isEnabled, !newerButton.isEnabled, logButton.isEnabled else {
            throw HostError(message: "Output failure retained stale navigation or disabled recovery")
        }
        openLog()
        let retryDeadline = Date().addingTimeInterval(5)
        while outputLoading, Date() < retryDeadline { RunLoop.current.run(until: Date().addingTimeInterval(0.01)) }
        guard outputPage != nil else { throw HostError(message: "Output failure could not be retried") }
        outputFilter.selectedSegment = 1
        outputFilterChanged()
        guard !detail.string.contains("synthetic next run"), outputPage?.shown == HistoryStore.maximumOutputLines else {
            throw HostError(message: "Page diagnostics changed pagination or exposed routine records")
        }
        let previousPage = outputPage
        let phase = "MFB_LOG_PHASE={\"schema_version\":1,\"phase\":\"processing\"}"
        let repeated = "[WARN] /synthetic/file.jpg: repeated warning 1"
        let groupedRows = [
            HistoryStore.Output.Row(sequence: 1, text: phase, diagnostic: false, pipeline: "IMG", line: phase),
            HistoryStore.Output.Row(sequence: 2, text: repeated, diagnostic: true, pipeline: "IMG", line: repeated),
            HistoryStore.Output.Row(sequence: 3, text: "ERR: " + repeated, diagnostic: true, pipeline: "IMG", line: "ERR: " + repeated),
        ]
        outputPage = HistoryStore.Output(rows: groupedRows, total: 100, upper: 100, firstOrdinal: 1, issues: [])
        outputFilterChanged()
        guard detail.string.contains(localized("history.output.diagnostic_groups", 2, 1)),
              detail.string.contains(localized("history.output.diagnostics_note")),
              detail.string.contains(localized("log.phase.processing")),
              !detail.string.contains("ERR: " + repeated), outputPage?.total == 100 else {
            throw HostError(message: "Diagnostic group presentation repeated logs or claimed whole-batch failure counts")
        }
        outputFilter.selectedSegment = 0
        outputFilterChanged()
        guard detail.string.contains(phase), detail.string.contains("ERR: " + repeated), outputPage?.shown == 3 else {
            throw HostError(message: "All output did not retain the original diagnostic and phase records")
        }
        let unreadable = localized("history.output.row_issue", Int64(4))
        let rowsWithGap = groupedRows + [HistoryStore.Output.Row(sequence: 4, text: unreadable, diagnostic: true, pipeline: nil, line: nil)]
        outputPage = HistoryStore.Output(rows: rowsWithGap, total: 100, upper: 100, firstOrdinal: 1, issues: [unreadable])
        renderOutput()
        guard detail.string.contains(localized("history.output.visible_page", 3, 4)), detail.string.contains(unreadable) else {
            throw HostError(message: "An unreadable row was counted as displayed content")
        }
        let previousPrivacy = preferences.object(forKey: DisplayPrivacy.preferenceKey)
        preferences.set(true, forKey: DisplayPrivacy.preferenceKey)
        renderOutput()
        let privateText = detail.string
        if let previousPrivacy { preferences.set(previousPrivacy, forKey: DisplayPrivacy.preferenceKey) }
        else { preferences.removeObject(forKey: DisplayPrivacy.preferenceKey) }
        guard privateText.contains(localized("history.output.visible_page", 2, 4)),
              privateText.contains(unreadable), !privateText.contains(phase) else {
            throw HostError(message: "Private history counted a hidden or unreadable row as displayed content")
        }
        outputPage = previousPage
        outputFilter.selectedSegment = 1
        outputFilterChanged()
        olderOutput()
        table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        showSelected()
        RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        guard outputFilter.selectedSegment == 0, detailMode.selectedSegment == 0, outputPage == nil,
              status.stringValue == localized("history.shown", displayed.count, entries.count),
              !detail.string.contains("synthetic next run") else {
            throw HostError(message: "Selection did not reset page filtering or reject stale navigation")
        }
        openLog()
        applyFilter()
        RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        guard outputPage == nil, detailMode.selectedSegment == 0 else {
            throw HostError(message: "History filtering accepted stale output")
        }
        table.selectRowIndexes(IndexSet(integer: 1), byExtendingSelection: false)
        showSelected()
        detailMode.selectedSegment = 3
        detailModeChanged()
        let issueDeadline = Date().addingTimeInterval(30)
        while issueScanControl != nil, Date() < issueDeadline { RunLoop.current.run(until: Date().addingTimeInterval(0.01)) }
        guard issueScanControl == nil else { throw HostError(message: "Whole-batch issue scan did not finish within 30 seconds") }
        guard let issues = batchIssueResult else { throw HostError(message: "Whole-batch issue scan failed: \(detail.string)") }
        guard issues.occurrences == 999 else { throw HostError(message: "Whole-batch issue occurrences: \(issues.occurrences), expected 999") }
        guard issues.scannedRows == 1_002 else { throw HostError(message: "Whole-batch scanned rows: \(issues.scannedRows), expected 1002") }
        guard detail.string.contains(localized("history.batch_issues.totals", 999, 3)) else {
            throw HostError(message: "Whole-batch issue totals were not displayed")
        }
        guard detail.string.contains(localized("history.batch_issues.original_first")) else { throw HostError(message: "Whole-batch original evidence label is missing") }
        guard detail.string.contains("ERR: \u{001B}[33m") else { throw HostError(message: "Whole-batch raw evidence is missing") }
        guard outputNavigation.isHidden else { throw HostError(message: "Whole-batch page navigation is visible") }
        guard !olderButton.isEnabled else { throw HostError(message: "Whole-batch older-page button is enabled") }
        guard !newerButton.isEnabled else { throw HostError(message: "Whole-batch newer-page button is enabled") }
        guard exportButton.isEnabled else { throw HostError(message: "Whole-batch issue view disabled export") }
        let batchEntry = selected!
        batchIssueResult = nil
        detailMode.selectedSegment = 2
        detailModeChanged()
        let reasonDeadline = Date().addingTimeInterval(5)
        while issueScanControl != nil, Date() < reasonDeadline { RunLoop.current.run(until: Date().addingTimeInterval(0.01)) }
        guard batchIssueResult != nil, status.stringValue == localized("history.shown", displayed.count, entries.count),
              !failedStatus.stringValue.contains(localized("history.file_failure.loading")) else {
            throw HostError(message: "Completed file-reason read retained a loading status")
        }
        detailMode.selectedSegment = 3
        loadBatchIssues(entry: batchEntry)
        let selectionControl = issueScanControl!
        table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
        showSelected()
        RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        guard selectionControl.isCancelled, issueScanControl == nil, batchIssueResult == nil,
              detailMode.selectedSegment == 0, !detail.string.contains(localized("history.batch_issues.title")) else {
            throw HostError(message: "Changing selection did not cancel the issue reader or reject stale publication")
        }
        detailMode.selectedSegment = 3
        loadBatchIssues(entry: selected!)
        let closedControl = issueScanControl!
        windowWillClose(Notification(name: NSWindow.willCloseNotification, object: window))
        RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        guard closedControl.isCancelled, issueScanControl == nil, batchIssueResult == nil else {
            throw HostError(message: "Closing History left an issue reader or published cancelled counts")
        }
        resetOutput()
    }
}

private func runHistoryRemovalSelfTests() throws {
    guard HistoryRemovalEvidenceError.matches("Error: History cleanup snapshot exceeds its bounded read budget"),
          !HistoryRemovalEvidenceError.matches("Error: database is locked") else {
        throw HostError(message: "History removal preview confused an evidence limit with storage contention")
    }
    let directory = URL(fileURLWithPath: "/private/tmp/synthetic-history-removal")
    let database = directory.appendingPathComponent("history.sqlite3")
    func entry(_ run: String, index: Int) -> HistoryEntry {
        var value = HistoryEntry(id: "display-only:\(index)", stamp: "synthetic-session", audit: database, timestamp: "2026-10-25")
        value.context = HistoryContext(schema_version: 1, inputs: ["/synthetic/private-normal.jpeg"], output: nil,
            backup: nil, mode: "standard", dry_run: false, in_place: false, shortest_path: false,
            version: nil, retry: nil, resume: nil, no_resume: nil, output_sequence: 0, run_id: run)
        value.finished = HistoryFinished(schema_version: 1, outcome: "completed", error: nil, output_sequence: 4,
                                         completed_with_file_errors: nil, photos_quarantine_blocked: nil)
        return value
    }
    func require(_ value: Bool, _ message: String) throws { if !value { throw HostError(message: message) } }
    func reject(_ operation: () throws -> Void) throws {
        do { try operation() } catch { return }
        throw HostError(message: "History removal accepted unavailable or contradictory evidence")
    }
    let first = entry("run-one", index: 3)
    let second = entry("run-two", index: 7)
    let request = try HistoryRemovalRequest(entries: [first, second], directory: directory)
    try require(request.runs?.map(\.run_id) == ["run-one", "run-two"]
                && request.runs?.allSatisfy { $0.session_id == "synthetic-session" } == true,
                "History removal used presentation row identity")
    let single = try HistoryRemovalRequest(entries: [first], directory: directory)
    try require(single.runs?.count == 1, "History removal lost single selection")
    for fixtureRequest in [single, request] {
        let fixturePreview = try HistoryRemovalPreview.decode(historyRemovalFixtureOutput(fixtureRequest, directory: directory),
            request: fixtureRequest, directory: directory)
        var fixtureExecution = fixtureRequest
        fixtureExecution.snapshot_token = fixturePreview.snapshot_token
        let fixtureReceipt = try HistoryRemovalReceipt.decode(historyRemovalFixtureOutput(fixtureExecution, directory: directory),
            preview: fixturePreview)
        try require(fixtureReceipt.status == "completed" && fixtureReceipt.removed_runs == UInt64(fixtureRequest.runs?.count ?? 0),
            "History removal visual fixture did not encode a valid single/multiple-selection round trip")
    }
    try reject { _ = try HistoryRemovalRequest(entries: [first, first], directory: directory) }
    var legacy = first
    legacy.legacy = true
    try reject { _ = try HistoryRemovalRequest(entries: [legacy], directory: directory) }
    var unfinished = first
    unfinished.finished = nil
    try reject { _ = try HistoryRemovalRequest(entries: [unfinished], directory: directory) }
    var force = try HistoryRemovalRequest(entries: [legacy, unfinished], directory: directory, force: true)
    let forceData = try historyRemovalFixtureOutput(force, directory: directory)
    try reject { _ = try HistoryRemovalPreview.decode(forceData, request: request, directory: directory) }
    let forcePreview = try HistoryRemovalPreview.decode(forceData, request: force, directory: directory)
    force.snapshot_token = forcePreview.snapshot_token
    let forceReceipt = try HistoryRemovalReceipt.decode(historyRemovalFixtureOutput(force, directory: directory), preview: forcePreview)
    try require(force.runs == nil && forceReceipt.force_sessions == ["synthetic-session"],
                "Forced History removal did not require exact whole-session identity")
    let token = String(repeating: "a", count: 64)
    let artifact: [String: Any] = ["path": directory.appendingPathComponent("private-normal.log").path,
        "scope": "registered_file", "status": "delete", "reason": "registered session file"]
    let retained: [String: Any] = ["path": directory.path, "scope": "unregistered_external_logs", "status": "retained", "reason": "unowned logs remain"]
    let value: [String: Any] = ["schema_version": 1, "kind": "history_cleanup_preview", "source": database.path,
        "snapshot_token": token, "runs": [["session_id": "synthetic-session", "run_id": "run-one"],
            ["session_id": "synthetic-session", "run_id": "run-two"]], "event_rows": 4, "output_rows": 8,
        "event_bytes": 200, "output_bytes": 400, "artifacts": [artifact, retained], "can_execute": true,
        "external_log_scope": "registered_session_logs_only"]
    func preview(_ fields: [String: Any]) throws -> HistoryRemovalPreview {
        try HistoryRemovalPreview.decode(JSONSerialization.data(withJSONObject: fields), request: request, directory: directory)
    }
    let approved = try preview(value)
    try require(!approved.detail(privacy: true).contains("private-normal.log")
        && !approved.detail(privacy: true).contains(directory.path)
        && approved.detail(privacy: false).contains("private-normal.log"), "History removal preview leaked a normal or expected-retained log path")
    var problemPreview = value
    problemPreview["artifacts"] = [["path": directory.appendingPathComponent("owned-problem.log").path,
        "scope": "registered_file_problem", "status": "retained", "reason": "registered identity could not be verified"], retained]
    try require(try preview(problemPreview).detail(privacy: true).contains("owned-problem.log"),
        "History removal privacy hid an actual retained-log problem")
    var invalid = value
    invalid["source"] = "/different/history.sqlite3"
    try reject { _ = try preview(invalid) }
    invalid = value; invalid["snapshot_token"] = "stale"
    try reject { _ = try preview(invalid) }
    invalid = value; invalid["runs"] = [["session_id": "synthetic-session", "run_id": "other-run"]]
    try reject { _ = try preview(invalid) }
    var execution = request
    execution.snapshot_token = approved.snapshot_token
    let arguments = try execution.arguments(directory: directory)
    guard let encoded = arguments.firstIndex(of: "--history-cleanup").map({ arguments[$0 + 1] }),
          let body = try JSONSerialization.jsonObject(with: Data(encoded.utf8)) as? [String: Any] else {
        throw HostError(message: "History removal did not construct an explicit backend request")
    }
    try require(body["snapshot_token"] as? String == token && arguments.contains("--yes")
        && !encoded.contains("display-only"), "History removal lost the approved snapshot or run identities")
    let receipt: [String: Any] = ["schema_version": 1, "kind": "history_cleanup_receipt", "status": "completed",
        "database_committed": true, "removed_runs": 2, "event_rows": 4, "output_rows": 8,
        "removed_artifacts": 1, "retained_artifacts": [retained], "failed_artifacts": []]
    let completedReceipt = try HistoryRemovalReceipt.decode(JSONSerialization.data(withJSONObject: receipt), preview: approved)
    try require(!completedReceipt.detail(privacy: true).contains(directory.path)
        && completedReceipt.detail(privacy: false).contains(directory.path),
        "History removal receipt leaked an expected-retained normal log path")
    var badReceipt = receipt; badReceipt["removed_runs"] = 1
    try reject { _ = try HistoryRemovalReceipt.decode(JSONSerialization.data(withJSONObject: badReceipt), preview: approved) }
    badReceipt = receipt; badReceipt["removed_artifacts"] = 0
    try reject { _ = try HistoryRemovalReceipt.decode(JSONSerialization.data(withJSONObject: badReceipt), preview: approved) }
    var partial = receipt
    partial["status"] = "partial"; partial["removed_artifacts"] = 0
    partial["failed_artifacts"] = [["path": directory.appendingPathComponent("recovery.log").path,
        "scope": "registered_file", "status": "failed", "reason": "owned file retained at recovery path"]]
    let partialReceipt = try HistoryRemovalReceipt.decode(JSONSerialization.data(withJSONObject: partial), preview: approved)
    try require(partialReceipt.detail(privacy: true).contains("recovery.log"), "History removal hid an actual cleanup problem")
}

func runProcessingHistorySelfTests() throws {
    try runHistoryRemovalSelfTests()
    let fixtureURL = URL(fileURLWithPath: "/synthetic/session_audit_test.jsonl")
    func records(_ events: [String]) throws -> Data {
        var data = Data()
        for event in events {
            data.append(try JSONSerialization.data(withJSONObject: ["ts": "2026-10-04T01:02:03Z", "event": event]))
            data.append(0x0a)
        }
        return data
    }
    func payload(_ event: String, _ value: [String: Any]) throws -> String {
        event + "=" + String(decoding: try JSONSerialization.data(withJSONObject: value), as: UTF8.self)
    }
    let context = try payload("MFB_HISTORY_CONTEXT", ["schema_version": 1, "inputs": ["/synthetic/input"],
        "output": NSNull(), "backup": NSNull(), "mode": "standard", "dry_run": false, "in_place": false, "shortest_path": false])
    let media: [String: Any] = ["active": true, "succeeded": 2, "skipped": 1, "ignored": 0, "failed": 0,
                               "unprocessed": 0, "exit_code": 0]
    let inactive: [String: Any] = ["active": false, "succeeded": NSNull(), "skipped": NSNull(),
        "ignored": NSNull(), "failed": NSNull(), "unprocessed": NSNull(), "exit_code": NSNull()]
    let summaryValue: [String: Any] = ["schema_version": 1, "count_scope": "processor_outcomes", "img": media, "vid": inactive,
        "integrity": ["state": NSNull(), "issue_count": NSNull()], "failed_files": [], "skipped_files": []]
    let summary = try payload("MFB_HISTORY_SUMMARY", summaryValue)
    let completed = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "outcome": "completed", "error": NSNull()])
    let failed = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "outcome": "failed", "error": "synthetic final failure"])
    let cancelled = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "outcome": "cancelled", "error": NSNull()])
    func parsed(_ events: [String]) throws -> HistoryAudit { HistoryStore.parse(data: try records(events), stamp: "test", audit: fixtureURL) }
    func require(_ condition: Bool, _ message: String) throws { if !condition { throw HostError(message: message) } }
    var unstartedXMPEvents: [String] = []
    do {
        let run = "run-planned-img", hash = String(repeating: "b", count: 64), file = "/synthetic/input/a.png"
        let ctx = try payload("MFB_HISTORY_CONTEXT", ["schema_version": 1, "run_id": run, "inputs": ["/synthetic/input"],
            "output": "/synthetic/out", "mode": "images", "dry_run": false, "in_place": false, "shortest_path": false])
        let observation: [String: Any] = ["schema_version": 1, "source": file, "resolved": file, "content_blake3": hash,
            "identity": ["size": 26, "modified_time": ["secs_since_epoch": 1, "nanos_since_epoch": 0],
                         "device": 1, "inode": 7, "changed_time": [1, 0]]]
        let target: [String: Any] = ["output_directory": "/synthetic/out", "base_directory": "/synthetic/input", "in_place": false]
        let sourceJSON = String(decoding: try JSONSerialization.data(withJSONObject: observation), as: UTF8.self)
        let args = ["run", file, "--output", "/synthetic/out", "--base-dir", "/synthetic/input", "--apple-compat", "--planned-source", sourceJSON]
        let fingerprint = HistoryFilePlan.argumentsFingerprint(args)
        try require(HistoryFilePlan.argumentsFingerprint(["", "--output", "界面/é", "e\u{301}"]) == "a6dfea5d50f359bd01a8f1471d521574e9ac74cbc71dfdbf19e82f6709d348a0", "IMG argument digest changed its byte representation")
        let plan: [String: Any] = ["schema_version": 1, "run_id": run, "invocation_id": "call-1", "action": "submit_img",
            "pipeline": "img", "input_argument": file, "target": target, "source": observation, "arguments_sha256": fingerprint]
        let item = try payload("MFB_HISTORY_FILE_PLAN", plan)
        let invocation: [String: Any] = ["schema_version": 1, "run_id": run, "invocation_id": "call-1", "state": "launch_requested",
            "pipeline": "img", "program_requested": "img", "program_path": "/tools/img", "arguments": args, "plan_arguments_sha256": fingerprint,
            "binary": ["scope": "observed_before_launch", "bytes": 4, "blake3": hash]]
        let request = try payload("MFB_HISTORY_INVOCATION", invocation)
        let firstPlan = plan.merging(["queue_index": 0, "queue_total": 2]) { _, new in new }
        let otherFile = "/synthetic/input/b.png"
        let otherSource = observation.merging(["source": otherFile, "resolved": otherFile]) { _, new in new }
        var otherArgs = args
        otherArgs[1] = otherFile
        otherArgs[8] = String(decoding: try JSONSerialization.data(withJSONObject: otherSource), as: UTF8.self)
        let otherDigest = HistoryFilePlan.argumentsFingerprint(otherArgs)
        let secondPlan = firstPlan.merging(["queue_index": 1, "invocation_id": "call-2", "source": otherSource,
            "input_argument": otherFile, "arguments_sha256": otherDigest]) { _, new in new }
        let first = try payload("MFB_HISTORY_FILE_PLAN", firstPlan), second = try payload("MFB_HISTORY_FILE_PLAN", secondPlan)
        let plans = [ctx, first, second]
        let spawn = try payload("MFB_HISTORY_WORKER_EXECUTION", ["schema_version": 1, "scope": "os_child_process", "run_id": run,
            "invocation_id": "call-1", "pipeline": "img", "state": "spawned", "pid": 4321])
        let legacyExit = try payload("MFB_HISTORY_WORKER_EXECUTION", ["schema_version": 1, "scope": "os_child_process", "run_id": run,
            "invocation_id": "call-1", "pipeline": "img", "state": "exited", "pid": 4321, "signal": 15])
        let normalExit = try payload("MFB_HISTORY_WORKER_EXECUTION", ["schema_version": 1, "scope": "os_child_process", "run_id": run,
            "invocation_id": "call-1", "pipeline": "img", "state": "exited", "pid": 4321, "exit_code": 1])
        func oldExitSummary(_ mediaValues: [String: Any]) throws -> String {
            try payload("MFB_HISTORY_SUMMARY", summaryValue.merging(["run_id": run, "img": mediaValues]) { _, new in new })
        }
        let legacySummary = try oldExitSummary(media.merging(["exit_code": -1]) { _, new in new })
        let signalled = [ctx, first, second, request, spawn, legacyExit]
        let endFailed = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "run_id": run, "outcome": "failed", "error": "synthetic"])
        let endCancelled = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "run_id": run, "outcome": "cancelled"])
        let endCompleted = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "run_id": run, "outcome": "completed"])
        for end in [endFailed, endCancelled] {
            let recovered = try parsed(signalled + [legacySummary, end]).entries[0]
            try require(recovered.issues.isEmpty && recovered.summary?.img.succeeded == 2 && recovered.summary?.img.exit_code == nil,
                        "Uniquely witnessed historical signal did not preserve known outcomes")
        }
        let sizeIssue = try payload("MFB_HISTORY_SUMMARY", summaryValue.merging(["run_id": run, "size_invalid": true,
            "img": media.merging(["exit_code": -1]) { _, new in new }]) { _, new in new })
        var sizeOnly = try parsed(signalled + [sizeIssue, endFailed]).entries[0]
        try require(sizeOnly.exportableSignalSizeIssue && sizeOnly.summary?.img.exit_code == nil && sizeOnly.summary?.size == nil,
                    "An explicitly invalid size obscured a witnessed failed worker in its diagnostic export")
        sizeOnly.issues.append("another unresolved issue")
        try require(!sizeOnly.exportableSignalSizeIssue, "An independent diagnostic issue was bypassed")
        let secondRequest = try payload("MFB_HISTORY_INVOCATION", invocation.merging(["invocation_id": "call-2",
            "arguments": otherArgs, "plan_arguments_sha256": otherDigest]) { _, new in new })
        for events in [signalled + [legacySummary], signalled + [legacySummary, endCompleted],
                       signalled + [secondRequest, legacySummary, endFailed], signalled + [legacySummary, secondRequest, endFailed],
                       [ctx, first, second, request, spawn, normalExit, legacySummary, endFailed],
                       signalled + [try oldExitSummary(media.merging(["exit_code": -2]) { _, new in new }), endFailed],
                       signalled + [try oldExitSummary(media.merging(["exit_code": -1, "succeeded": -1]) { _, new in new }), endFailed]] {
            let invalid = try parsed(events).entries[0]
            try require(invalid.summary == nil && invalid.contradictoryFields.contains("summary"),
                        "Invalid or ambiguous termination restored a historical summary")
        }
        let closure: [String: Any] = ["schema_version": 1, "scope": "undispatched_standard_img_tail", "run_id": run,
            "first_index": 1, "queue_total": 2, "tail_sha256": HistoryFilePlan.argumentsFingerprint(["call-2", otherDigest])]
        let stop = try payload("MFB_HISTORY_FILE_QUEUE_STOP", closure)
        let queueHistory = plans + [request, spawn, stop]
        let confirmed = HistoryFileQueueCounts.confirmed(total: 2, started: 1, notStarted: 1, unknown: 0)
        let mixedContext = ctx.replacingOccurrences(of: #""images""#, with: #""auto""#)
        let vidPlan = secondPlan.merging(["schema_version": 2, "pipeline": "vid", "action": "submit_vid"]) { _, new in new }
        let v2First = try payload("MFB_HISTORY_FILE_PLAN", firstPlan.merging(["schema_version": 2]) { _, new in new })
        let v2Video = try payload("MFB_HISTORY_FILE_PLAN", vidPlan)
        let mixed = [mixedContext, v2First, v2Video]
        let mediaStop = try payload("MFB_HISTORY_FILE_QUEUE_STOP", closure.merging(["schema_version": 2,
            "scope": "undispatched_standard_media_tail"]) { _, new in new })
        do {
            let sidecar = "/synthetic/input/A.PNG.XmP"
            let sideObservation = observation.merging(["source": sidecar, "resolved": sidecar]) { _, new in new }
            let present = String(decoding: try JSONSerialization.data(withJSONObject: ["present": sideObservation]), as: UTF8.self)
            func v3(_ witness: String, arguments: [String]) throws -> String {
                try payload("MFB_HISTORY_FILE_PLAN", firstPlan.merging(["schema_version": 3, "queue_total": 1,
                    "planned_xmp": witness, "img_fidelity": ["source_format": "png", "source_semantics": "confirmed_lossless"],
                    "arguments_sha256": HistoryFilePlan.argumentsFingerprint(arguments)]) { _, new in new })
            }
            for witness in [#""absent""#, #""ambiguous""#, present] {
                let workerArgs = args + ["--planned-xmp", witness]
                let planEvent = try v3(witness, arguments: workerArgs)
                let fp = HistoryFilePlan.argumentsFingerprint(workerArgs)
                let tail = HistoryFilePlan.argumentsFingerprint(["call-1", fp, witness])
                let tailEvent = try payload("MFB_HISTORY_FILE_QUEUE_STOP", closure.merging(["schema_version": 3, "queue_total": 1,
                    "first_index": 0, "scope": "undispatched_standard_media_tail", "tail_sha256": tail]) { _, new in new })
                if witness == present {
                    let exportContext = try payload("MFB_HISTORY_CONTEXT", ["schema_version": 1, "run_id": run, "inputs": ["/synthetic/input"],
                        "output": "/synthetic/out", "mode": "images", "dry_run": false, "in_place": false,
                        "shortest_path": false, "output_sequence": 0])
                    unstartedXMPEvents = [exportContext, planEvent, tailEvent]
                }
                let pending = try parsed([ctx, planEvent, tailEvent]).entries[0]
                try require(pending.issues.isEmpty && pending.filePlans["call-1"]?.planned_xmp == witness
                    && pending.fileQueueCounts == .confirmed(total: 1, started: 0, notStarted: 1, unknown: 0),
                    "Unlaunched media lost its planned XMP observation")
                let request = try payload("MFB_HISTORY_INVOCATION", invocation.merging(["arguments": workerArgs, "plan_arguments_sha256": fp]) { _, new in new })
                try require(try parsed([ctx, planEvent, request]).entries[0].issues.isEmpty, "Matching XMP witness rejected")
                let rejected = try payload("MFB_HISTORY_FILE_ADMISSION", ["schema_version": 1, "run_id": run, "invocation_id": "call-1",
                    "pipeline": "img", "state": "rejected_before_spawn", "reason_code": "source_admission_changed"])
                let bound = [ctx, planEvent, request]
                let linkRejection = rejected.replacingOccurrences(of: "source_admission_changed", with: "source_leaf_symlink")
                try require(try parsed(bound + [linkRejection]).entries[0].rejectedBeforeSpawn == ["call-1"],
                    "A rejected symbolic link lost its before-spawn receipt")
                let refused = try parsed(bound + [rejected]).entries[0]
                try require(refused.issues.isEmpty && refused.rejectedBeforeSpawn == ["call-1"] && refused.workerExecutions.isEmpty
                    && refused.fileQueueCounts == .confirmed(total: 1, started: 0, notStarted: 1, unknown: 0)
                    && refused.fileQueueStop == nil && refused.executionWithoutPIDText("call-1") == localized("history.worker.execution.rejected_before_spawn"),
                    "Bound prelaunch refusal lost its queue position")
                for broken in [[ctx, planEvent, rejected], bound + [spawn, rejected], bound + [rejected, spawn],
                               bound + [rejected, rejected], bound + [rejected, endCompleted]] {
                    try require(try parsed(broken).entries[0].fileQueueCounts == .invalid, "Conflicting prelaunch refusal accepted")
                }
                let replaced = try v3(witness == present ? #""ambiguous""# : present, arguments: workerArgs)
                try require(try parsed([ctx, replaced, request]).entries[0].invocationEvidenceInvalid
                    && parsed([ctx, replaced, tailEvent]).entries[0].fileQueueCounts == .invalid, "Substituted XMP witness accepted")
            }
            let outside = present.replacingOccurrences(of: "A.PNG.XmP", with: "other.xmp")
            for invalid in ["null", #"{"present":null}"#, #"{"absent":true}"#, outside] {
                try require(try parsed([ctx, v3(invalid, arguments: args)]).entries[0].fileQueueCounts == .invalid,
                    "Malformed or unrelated XMP witness was accepted")
            }
            let wrongFidelity = try v3(#""absent""#, arguments: args)
                .replacingOccurrences(of: "confirmed_lossless", with: "jpeg_reconstruction")
            try require(try parsed([ctx, wrongFidelity]).entries[0].fileQueueCounts == .invalid,
                "A JPEG reconstruction plan was accepted for a PNG header")
            let duplicate = args + ["--planned-source", sourceJSON, "--planned-xmp", present]
            let duplicateHash = HistoryFilePlan.argumentsFingerprint(duplicate)
            let duplicateRequest = try payload("MFB_HISTORY_INVOCATION", invocation.merging(
                ["arguments": duplicate, "plan_arguments_sha256": duplicateHash]) { _, new in new })
            try require(try parsed([ctx, v3(present, arguments: duplicate), duplicateRequest]).entries[0].invocationEvidenceInvalid,
                "Duplicate source proof accepted")
            let legacy = try parsed([ctx, v2First]).entries[0]
            try require(legacy.filePlans["call-1"]?.img_fidelity == nil, "Legacy file plan invented fidelity evidence")
            try require(legacy.filePlans["call-1"]?.planned_xmp == nil,
                "Legacy file plan invented an XMP observation")
            let aaePath = "/synthetic/input/A.AAE"
            let aaeSource = observation.merging(["source": aaePath, "resolved": aaePath]) { _, new in new }
            let aaePresent = String(decoding: try JSONSerialization.data(withJSONObject: ["present": aaeSource]), as: UTF8.self)
            for aae in [#""absent""#, #""ambiguous""#, aaePresent] {
                let workerArgs = args + ["--planned-xmp", present, "--planned-aae", aae]
                let fp = HistoryFilePlan.argumentsFingerprint(workerArgs)
                let v4 = try payload("MFB_HISTORY_FILE_PLAN", firstPlan.merging(["schema_version": 4, "queue_total": 1,
                    "planned_xmp": present, "planned_aae": aae, "arguments_sha256": fp]) { _, new in new })
                let request = try payload("MFB_HISTORY_INVOCATION", invocation.merging(["arguments": workerArgs, "plan_arguments_sha256": fp]) { _, new in new })
                let tail = HistoryFilePlan.argumentsFingerprint(["call-1", fp, present, aae])
                let stop = try payload("MFB_HISTORY_FILE_QUEUE_STOP", closure.merging(["schema_version": 4, "queue_total": 1,
                    "first_index": 0, "scope": "undispatched_standard_media_tail", "tail_sha256": tail]) { _, new in new })
                try require(try parsed([ctx, v4, request]).entries[0].issues.isEmpty
                    && parsed([ctx, v4, stop]).entries[0].fileQueueCounts == .confirmed(total: 1, started: 0, notStarted: 1, unknown: 0),
                    "Matching AAE witness or queue digest rejected")
                let fakeStop = stop.replacingOccurrences(of: tail, with: HistoryFilePlan.argumentsFingerprint(["call-1", fp, present]))
                try require(try parsed([ctx, v4, fakeStop]).entries[0].fileQueueCounts == .invalid,
                    "AAE-free queue receipt accepted")
                let changed = try payload("MFB_HISTORY_FILE_PLAN", firstPlan.merging(["schema_version": 4, "queue_total": 1,
                    "planned_xmp": present, "planned_aae": aae == #""absent""# ? #""ambiguous""# : #""absent""#,
                    "arguments_sha256": fp]) { _, new in new })
                try require(try parsed([ctx, changed, request]).entries[0].invocationEvidenceInvalid,
                    "Substituted AAE accepted")
            }
            let wrongAAE = aaePresent.replacingOccurrences(of: "A.AAE", with: "a.png.AAE")
            let invalidAAE = try payload("MFB_HISTORY_FILE_PLAN", firstPlan.merging(["schema_version": 4, "queue_total": 1,
                "planned_xmp": present, "planned_aae": wrongAAE]) { _, new in new })
            try require(try parsed([ctx, invalidAAE]).entries[0].fileQueueCounts == .invalid,
                "Media-name-appended AAE accepted")
        }
        let unplannedVideo = try payload("MFB_HISTORY_INVOCATION", invocation.filter { $0.key != "plan_arguments_sha256" }
            .merging(["pipeline": "vid", "invocation_id": "video-without-plan"]) { _, new in new })
        let mixedEntry = try parsed(mixed + [request, spawn, mediaStop]).entries[0]
        try require(try mixedEntry.fileQueueScope == .media && mixedEntry.fileQueueCounts == confirmed
            && parsed(mixed + [request, spawn]).entries[0].fileQueueCounts == .confirmed(total: 2, started: 1, notStarted: 0, unknown: 1)
            && parsed(mixed + [request, spawn, stop]).entries[0].fileQueueCounts == .invalid
            && parsed(mixed + [unplannedVideo]).entries[0].fileQueueCounts == .invalid
            && parsed([mixedContext, first, second, unplannedVideo]).entries[0].fileQueueScope == .images
            && !parsed([mixedContext, first, second, unplannedVideo]).entries[0].invocationEvidenceInvalid,
            "Standard mixed queue lost the distinction between started, undispatched, unknown and legacy IMG coverage")
        for broken in [[ctx, v2First, v2Video], [mixedContext, first, v2Video], [mixedContext, v2First, second],
                       [mixedContext, try payload("MFB_HISTORY_FILE_PLAN", plan.merging(["schema_version": 2]) { _, new in new })]] {
            try require(try parsed(broken).entries[0].fileQueueCounts == .invalid, "Inconsistent mixed media plan was counted")
        }
        let auxiliaryRequests = try (0..<1_000).map { index in
            try payload("MFB_HISTORY_INVOCATION", ["schema_version": 1, "run_id": run, "invocation_id": "aux-\(index)",
                "state": "launch_requested", "pipeline": "cmd", "program_requested": "probe", "arguments": [],
                "binary": ["scope": "observed_before_launch", "diagnostic": "synthetic"]])
        }
        try require(try parsed(plans + auxiliaryRequests + [request, spawn, stop]).entries[0].fileQueueCounts == confirmed,
                    "A valid planned request beyond 1,000 discarded the verified queue")
        let auxiliary = try payload("MFB_HISTORY_INVOCATION", ["schema_version": 1, "run_id": run, "invocation_id": "extra",
            "state": "launch_requested", "pipeline": "cmd", "program_requested": "probe", "arguments": [],
            "binary": ["scope": "observed_before_launch", "diagnostic": "synthetic"]])
        try require(try parsed(plans + auxiliaryRequests + [auxiliary]).entries[0].fileQueueCounts == .invalid,
                    "Unplanned requests exceeded the historical input limit")
        let falseRequest = auxiliary.replacingOccurrences(of: #""extra""#, with: #""call-1""#)
        try require(try parsed(plans + [falseRequest]).entries[0].fileQueueCounts == .invalid,
                    "An unrelated request used a planned invocation's identity")
        let stopped = try parsed(queueHistory).entries[0]
        try require(try stopped.fileQueueCounts == confirmed && stopped.summary == nil && stopped.verification == nil
            && parsed(plans + [request]).entries[0].fileQueueCounts == .confirmed(total: 2, started: 0, notStarted: 0, unknown: 2)
            && parsed(plans + [request, stop]).entries[0].fileQueueCounts == .confirmed(total: 2, started: 0, notStarted: 1, unknown: 1)
            && parsed(plans + [request, spawn]).entries[0].fileQueueCounts == .confirmed(total: 2, started: 1, notStarted: 0, unknown: 1)
            && parsed([ctx, first]).entries[0].fileQueueCounts == .partial(observed: 1, started: 0)
            && parsed([ctx, item, request, spawn]).entries[0].fileQueueCounts == .partial(observed: 1, started: 1),
            "Queue evidence confused requested, spawned, undispatched, interrupted, or legacy coverage")
        for state in ["failed", "cancelled", "completed"] {
            let end = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "run_id": run, "outcome": state,
                "error": state == "failed" ? "synthetic" as Any : NSNull()])
            try require(try parsed(queueHistory + [end]).entries[0].fileQueueCounts == (state == "completed" ? .invalid : confirmed),
                        "Terminal status misrepresented the undispatched queue")
        }
        let late = try payload("MFB_HISTORY_INVOCATION", invocation.merging(["invocation_id": "call-2",
            "arguments": otherArgs, "plan_arguments_sha256": otherDigest]) { _, new in new })
        let badStop = try payload("MFB_HISTORY_FILE_QUEUE_STOP", closure.merging(["tail_sha256": hash]) { _, new in new })
        let repeatedSource = try payload("MFB_HISTORY_FILE_PLAN", firstPlan.merging(["queue_index": 1, "invocation_id": "call-2"]) { _, new in new })
        for broken in [queueHistory + [stop], queueHistory + [late], plans + [late, stop], plans + [request, spawn, badStop],
                       [ctx, first, repeatedSource], [ctx, second]] {
            try require(try parsed(broken).entries[0].fileQueueCounts == .invalid, "Conflicting queue facts were counted")
        }
        var cut = try records(queueHistory)
        cut.append(Data("{broken row".utf8))
        let cutEntry = HistoryStore.parse(data: cut, stamp: "cut", audit: fixtureURL).entries[0]
        try require(cutEntry.fileQueueCounts == .partial(observed: 2, started: 1), "Unreadable history rows claimed complete queue coverage")
        let pending = try parsed([ctx, item]).entries[0]
        let started = try parsed([ctx, item, request]).entries[0]
        try require(pending.issues.isEmpty && pending.filePlans.count == 1 && pending.invocations.isEmpty && pending.workerExecutions.isEmpty
            && started.issues.isEmpty && started.invocations.count == 1 && started.workerExecutions.isEmpty, "IMG plan became an execution or lost its request")
        var changedTarget = args
        changedTarget[3] = "/synthetic/other"
        var changedSource = args
        changedSource[8] = sourceJSON.replacingOccurrences(of: hash, with: String(repeating: "a", count: 64))
        for changed in [changedTarget, changedSource, args + ["--size-tolerance-bytes=999"]] {
            let drift = try payload("MFB_HISTORY_INVOCATION", invocation.merging(["arguments": changed]) { _, new in new })
            try require(try parsed([ctx, item, drift]).entries[0].invocationEvidenceInvalid, "IMG request escaped its target or input witness")
        }
        for destination in ["/synthetic/out-other", "/synthetic/out/../other", "../out", "/synthetic/unrelated"] {
            var wrong = plan
            wrong["working_directory"] = "/synthetic"
            wrong["target"] = target.merging(["output_directory": destination]) { _, new in new }
            try require(try parsed([ctx, payload("MFB_HISTORY_FILE_PLAN", wrong)]).entries[0].contradictoryFields.contains("file_plan"),
                        "An unattempted IMG plan escaped its selected destination")
        }
        var relative = plan
        relative["working_directory"] = "/synthetic"
        relative["target"] = target.merging(["output_directory": "./out"]) { _, new in new }
        try require(try parsed([ctx, payload("MFB_HISTORY_FILE_PLAN", relative)]).entries[0].filePlans.count == 1,
                    "An equivalent recorded relative IMG target was rejected")
        let escaped = "/synthetic/input/../other/a.png"
        var traversal = plan
        traversal["input_argument"] = escaped
        traversal["source"] = observation.merging(["source": escaped, "resolved": "/synthetic/other/a.png"]) { _, new in new }
        try require(try parsed([ctx, payload("MFB_HISTORY_FILE_PLAN", traversal)]).entries[0].filePlans.isEmpty,
                    "An IMG source escaped through a parent component")
        let multi = try payload("MFB_HISTORY_CONTEXT", ["schema_version": 1, "run_id": run, "inputs": ["/synthetic/input", "/synthetic/sibling"],
            "output": "/synthetic", "mode": "images", "dry_run": false, "in_place": false, "shortest_path": false])
        let choices = try payload("MFB_HISTORY_INPUT_PLAN", ["schema_version": 1, "run_id": run, "inputs": [
            ["source": "/synthetic/input", "output": "/synthetic/out", "in_place": false, "requires_verification": true],
            ["source": "/synthetic/sibling", "output": "/synthetic/second", "in_place": false, "requires_verification": true]]])
        let swapped = plan.merging(["target": target.merging(["output_directory": "/synthetic/second"]) { _, new in new }]) { _, new in new }
        try require(try parsed([multi, choices, item]).entries[0].filePlans.count == 1
            && parsed([multi, choices, payload("MFB_HISTORY_FILE_PLAN", swapped)]).entries[0].filePlans.isEmpty,
                    "Multi-input IMG plan accepted a sibling's destination")
        try require(try parsed([ctx, request]).entries[0].invocationEvidenceInvalid, "IMG request accepted a missing planned identity")
        try require(try parsed([ctx, item, item]).entries[0].contradictoryFields.contains("file_plan"), "Duplicate IMG plan accepted")
        let old = try payload("MFB_HISTORY_INVOCATION", invocation.filter { $0.key != "plan_arguments_sha256" })
        try require(try parsed([ctx, old]).entries[0].issues.isEmpty, "Older IMG history required a new plan")
    }
    let deferredRun = "run-delivery-deferred"
    let deferredContext = try payload("MFB_HISTORY_CONTEXT", ["schema_version": 1, "run_id": deferredRun,
        "inputs": ["/synthetic/input"], "output": "/synthetic/output", "backup": NSNull(), "mode": "fast-img",
        "dry_run": false, "in_place": false, "shortest_path": true])
    let deferredReceipt: [String: Any] = ["schema_version": 1, "run_id": deferredRun,
        "source_directory": "/synthetic/input", "output_directory": "/synthetic/output",
        "succeeded": 0, "skipped": 0, "ignored": 0, "failed": 1, "unprocessed": 3, "encoded": 3,
        "photos_verified": 0, "source_retained": 4, "failed_sources_retained": 1, "failed_sources_verified": 1,
        "failed_source_verification_error": NSNull(), "retention_unknown_reason": NSNull(),
        "primary_cleanup_complete": false, "primary_verification_complete": true, "photos_delivery_deferred": true,
        "finalization_error": "synthetic Photos target unavailable"]
    var deferredSummary = summaryValue
    deferredSummary["run_id"] = deferredRun
    deferredSummary["img"] = ["active": true, "succeeded": 0, "skipped": 0, "ignored": 0,
        "failed": 1, "unprocessed": 3, "exit_code": 2]
    let deferredFinal = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "run_id": deferredRun,
        "outcome": "failed", "error": "fast-img exited with code 2"])
    let deliveryEvent = try payload("MFB_HISTORY_FAST_IMG_RESULT", deferredReceipt)
    let pathProof: [String: Any] = ["invocation_id": "synthetic-call-1",
        "verified_relative_paths": ["nested/映像.jpg"]]
    let scopedReceipt = try FastImgDeliveryReceipt.decode(payload("MFB_FAST_IMG_RESULT",
        deferredReceipt.merging(["failed_source_proof": pathProof]) { _, new in new }))!
    try require(scopedReceipt.recordsVerifiedSource("/synthetic/input/nested/映像.jpg", invocationID: "synthetic-call-1")
        && !scopedReceipt.recordsVerifiedSource("/synthetic/other/nested/映像.jpg", invocationID: "synthetic-call-1")
        && !scopedReceipt.recordsVerifiedSource("/synthetic/input/nested/映像.jpg", invocationID: "wrong-call"),
        "Failed source proof was not bound to the exact source and invocation")
    let scanFailure = try FastImgDeliveryReceipt.decode(payload("MFB_FAST_IMG_RESULT",
        deferredReceipt.merging(["failures_outside_retry_inventory": 1]) { _, new in new }))!
    try require(scopedReceipt.allFailedSourcesEligibleForRetry && !scanFailure.allFailedSourcesEligibleForRetry,
        "A verified scan failure was offered for retry without a saved admission")
    let unsafeProof = pathProof.merging(["verified_relative_paths": ["../outside.jpg"]]) { _, new in new }
    let unsafeReceipt = try payload("MFB_FAST_IMG_RESULT",
        deferredReceipt.merging(["failed_source_proof": unsafeProof]) { _, new in new })
    try require((try? FastImgDeliveryReceipt.decode(unsafeReceipt)) == nil,
        "Failed source proof accepted a relative traversal")
    let deliverySummary = try payload("MFB_HISTORY_SUMMARY", deferredSummary)
    let deferredEntry = try parsed([deferredContext, deliveryEvent, deliverySummary, deferredFinal]).entries[0]
    try require(deferredEntry.deliveryIsDeferred && deferredEntry.statusKey == "result.delivery_deferred"
        && deferredEntry.statusColor == .systemOrange && deferredEntry.succeededLabel == "0"
        && ProcessingHistoryPanel.render(deferredEntry).contains("/synthetic/output")
        && ProcessingHistoryPanel.render(deferredEntry).contains("synthetic Photos target unavailable"),
        "History lost deferred delivery evidence or claimed completed delivery")
    var retainedOnly = deferredReceipt
    retainedOnly["skipped"] = 4
    retainedOnly["ignored"] = 9
    retainedOnly["failed"] = 4
    retainedOnly["unprocessed"] = 0
    retainedOnly["encoded"] = 0
    retainedOnly["source_retained"] = 8
    retainedOnly["failed_sources_retained"] = 4
    retainedOnly["failed_sources_verified"] = 4
    retainedOnly["primary_verification_complete"] = false
    retainedOnly["photos_delivery_deferred"] = false
    retainedOnly["finalization_error"] = NSNull()
    retainedOnly["retained_only_complete"] = true
    let retainedOnlyDelivery = try payload("MFB_HISTORY_FAST_IMG_RESULT", retainedOnly)
    var retainedOnlySummary = deferredSummary
    retainedOnlySummary["img"] = ["active": true, "succeeded": 0, "skipped": 4, "ignored": 9,
                                  "failed": 4, "unprocessed": 0, "exit_code": 1]
    let retainedOnlyCounts = try payload("MFB_HISTORY_SUMMARY", retainedOnlySummary)
    let notRequested = try payload("MFB_HISTORY_OUTPUT_CLEANUP", ["schema_version": 1, "run_id": deferredRun,
        "output_path": "/synthetic/output", "outcome": "not_requested", "error": NSNull()])
    let retainedOnlyEnd = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "run_id": deferredRun,
        "outcome": "failed", "error": "batch completed with 4 failed sources", "completed_with_file_errors": true])
    let retainedOnlyEntry = try parsed([
        deferredContext, notRequested, retainedOnlyDelivery, retainedOnlyCounts, retainedOnlyEnd,
    ]).entries[0]
    try require(retainedOnlyEntry.retainedOnlySourceCount == 8
        && retainedOnlyEntry.statusKey == "history.status.file_failures" && retainedOnlyEntry.statusColor == .systemOrange
        && !retainedOnlyEntry.hasCleanupAttention && retainedOnlyEntry.needsAttention
        && ProcessingHistoryPanel.render(retainedOnlyEntry).contains(localized("result.retained_only_facts", "8")),
        "History lost corroborated retained originals or marked their lack of output as a cleanup failure")
    let unconfirmedRetainedOnly = try parsed([
        deferredContext, notRequested, retainedOnlyDelivery, retainedOnlyCounts, deferredFinal,
    ]).entries[0]
    try require(unconfirmedRetainedOnly.retainedOnlySourceCount == nil && unconfirmedRetainedOnly.statusColor == .systemRed,
        "History used a worker receipt to conceal the launcher's different terminal outcome")
    var quarantined = retainedOnly
    quarantined["failed"] = 0
    quarantined["failed_sources_retained"] = 0
    quarantined["failed_sources_verified"] = 0
    quarantined["unprocessed"] = 4
    quarantined["encoded"] = 4
    quarantined["photos_verified"] = 4
    quarantined["primary_verification_complete"] = true
    quarantined["retained_only_complete"] = false
    quarantined["photos_quarantine_blocked"] = 4
    quarantined["photos_quarantine_locations"] = ["working_copies": 0, "photos_originals": 4, "affected": 4]
    quarantined["finalization_error"] = "Gate 2 failed: quarantine expected=0 quarantined actual=4; wc preserved at /synthetic/output"
    let quarantinedDelivery = try payload("MFB_HISTORY_FAST_IMG_RESULT", quarantined)
    var quarantineSummary = retainedOnlySummary
    quarantineSummary["img"] = ["active": true, "succeeded": 0, "skipped": 4, "ignored": 9,
                                "failed": 0, "unprocessed": 4, "exit_code": 2]
    let quarantineCounts = try payload("MFB_HISTORY_SUMMARY", quarantineSummary)
    let quarantineCleanup = try payload("MFB_HISTORY_OUTPUT_CLEANUP", ["schema_version": 1, "run_id": deferredRun,
        "output_path": "/synthetic/output", "outcome": "verification_blocked", "error": NSNull()])
    var mixedReceipt = deferredReceipt
    mixedReceipt.merge(["succeeded": 2, "failed": 69, "unprocessed": 0, "encoded": 2,
        "photos_verified": 2, "source_retained": NSNull(), "failed_sources_retained": 69,
        "failed_sources_verified": 69, "failures_outside_retry_inventory": 3,
        "retention_unknown_reason": "incomplete retry inventory", "primary_cleanup_complete": true,
        "photos_delivery_deferred": false, "finalization_error": NSNull()] as [String: Any]) { _, new in new }
    var exactMixedSummary = deferredSummary
    exactMixedSummary["img"] = ["active": true, "succeeded": 2, "skipped": 0, "ignored": 0,
                                "failed": 69, "unprocessed": 0, "exit_code": 1]
    let exactMixedEnd = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "run_id": deferredRun,
        "outcome": "failed", "error": "fast-img exited with code 1"])
    let exactMixed = try parsed([deferredContext, quarantineCleanup,
        payload("MFB_HISTORY_FAST_IMG_RESULT", mixedReceipt), payload("MFB_HISTORY_SUMMARY", exactMixedSummary), exactMixedEnd]).entries[0]
    try require(exactMixed.hasMixedDeliveryFacts && exactMixed.statusColor == .systemOrange
        && exactMixed.statusLabel.contains(localized("result.mixed_delivery_facts", "2", "69"))
        && exactMixed.fastDeliveries.first?.allFailedSourcesEligibleForRetry == false,
        "History lost mixed delivery evidence or granted retry eligibility")
    mixedReceipt["failed_sources_verified"] = 68
    let unprovenMixed = try parsed([deferredContext, quarantineCleanup,
        payload("MFB_HISTORY_FAST_IMG_RESULT", mixedReceipt), payload("MFB_HISTORY_SUMMARY", exactMixedSummary), exactMixedEnd]).entries[0]
    try require(!unprovenMixed.hasMixedDeliveryFacts, "History overstated unverified retained originals")
    let quarantineEnd = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "run_id": deferredRun,
        "outcome": "failed", "error": "synthetic blocked delivery", "photos_quarantine_blocked": 4])
    let blocked = try parsed([deferredContext, quarantineCleanup, quarantinedDelivery, quarantineCounts, quarantineEnd]).entries[0]
    try require(blocked.confirmedPhotosQuarantine == 4 && blocked.statusKey == "result.final_photos_quarantine_title"
        && blocked.statusColor == .systemOrange && blocked.hasPending && blocked.hasCleanupAttention
        && ProcessingHistoryPanel.render(blocked).contains(localized("result.final_photos_quarantine_locations", "4", "0", "4")),
        "History presented the verified quarantine block as a generic failure or completed delivery")
    let cleanupNotProven = try parsed([deferredContext, quarantinedDelivery, quarantineCounts, quarantineEnd]).entries[0]
    try require(cleanupNotProven.confirmedPhotosQuarantine == nil && cleanupNotProven.statusColor == .systemRed,
        "History allowed a missing cleanup receipt to prove quarantine-only failure")
    var conflictingSummary = quarantineSummary
    conflictingSummary["integrity"] = ["state": "WARNINGS", "issue_count": 1]
    let conflictingCounts = try payload("MFB_HISTORY_SUMMARY", conflictingSummary)
    let conflicting = try parsed([deferredContext, quarantineCleanup, quarantinedDelivery, conflictingCounts, quarantineEnd]).entries[0]
    try require(conflicting.confirmedPhotosQuarantine == nil && conflicting.statusColor == .systemRed,
        "History allowed quarantine to mask independently reported integrity issues")
    quarantined.removeValue(forKey: "photos_quarantine_blocked")
    quarantined.removeValue(forKey: "photos_quarantine_locations")
    quarantined["primary_verification_complete"] = false
    let historicalQuarantine = try parsed([deferredContext, quarantineCleanup,
        payload("MFB_HISTORY_FAST_IMG_RESULT", quarantined), quarantineCounts, deferredFinal]).entries[0]
    try require(historicalQuarantine.confirmedPhotosQuarantine == nil && historicalQuarantine.statusColor == .systemRed
        && historicalQuarantine.statusKey == "result.final_photos_quarantine_review"
        && ProcessingHistoryPanel.render(historicalQuarantine).contains(localized("result.final_photos_quarantine", "4")),
        "Historical quarantine hid its reason or became a retrospectively corroborated result")
    for (key, value) in [("run_id", "another-run" as Any), ("source_directory", "/synthetic/other" as Any),
                         ("output_directory", "/synthetic/other" as Any), ("failed_sources_verified", 0 as Any),
                         ("primary_verification_complete", false as Any), ("unprocessed", 2 as Any)] {
        var changed = deferredReceipt
        changed[key] = value
        let entry = try parsed([deferredContext, try payload("MFB_HISTORY_FAST_IMG_RESULT", changed),
            deliverySummary, deferredFinal]).entries[0]
        try require(!entry.deliveryIsDeferred, "History accepted contradictory deferred evidence: \(key)")
    }
    let duplicateDelivery = try parsed([deferredContext, deliveryEvent, deliveryEvent, deliverySummary, deferredFinal]).entries[0]
    try require(duplicateDelivery.fastDeliveryInvalid && !duplicateDelivery.deliveryIsDeferred,
                "Duplicate delivery observations inflated a deferred result")
    var cancelledDelivery: [String: Any] = ["schema_version": 1, "run_id": deferredRun,
        "outcome": "cancelled", "error": NSNull()]
    let cancelledEntry = try parsed([deferredContext, deliveryEvent, deliverySummary,
        try payload("MFB_HISTORY_FINISHED", cancelledDelivery)]).entries[0]
    try require(cancelledEntry.statusKey == "history.status.cancelled", "Deferred delivery concealed cancellation")
    cancelledDelivery["outcome"] = "failed"
    cancelledDelivery["error"] = "synthetic crash"
    let crashedDelivery = try parsed([deferredContext, deliveryEvent, deliverySummary,
        try payload("MFB_HISTORY_FINISHED", cancelledDelivery)]).entries[0]
    try require(!crashedDelivery.deliveryIsDeferred, "Deferred delivery concealed an unexpected terminal failure")
    let deferredPlan = try payload("MFB_HISTORY_INPUT_PLAN", ["schema_version": 1, "run_id": deferredRun,
        "inputs": [["source": "/synthetic/input", "output": "/synthetic/output",
            "in_place": false, "requires_verification": true]]])
    let plannedDelivery = try parsed([deferredContext, deferredPlan, deliveryEvent, deliverySummary, deferredFinal]).entries[0]
    try require(!plannedDelivery.deliveryIsDeferred && plannedDelivery.verification == nil
        && plannedDelivery.contradictoryFields.contains("input_plan"),
        "An unsupported single-input plan bypassed History input validation")
    var unsafeSummary = deferredSummary
    unsafeSummary["integrity"] = ["state": "WARNINGS", "issue_count": 1]
    let unsafeDelivery = try parsed([deferredContext, deliveryEvent, try payload("MFB_HISTORY_SUMMARY", unsafeSummary), deferredFinal]).entries[0]
    try require(unsafeDelivery.statusKey == "result.unconfirmed", "Deferred delivery hid an independent integrity issue")
    try require(ProcessingHistoryPanel.render(unsafeDelivery).contains(localized("result.delivery_record_title"))
        && !ProcessingHistoryPanel.render(unsafeDelivery).contains(localized("result.delivery_deferred")),
        "A historical delivery receipt overrode the unconfirmed primary verdict")
    func diagnosticRow(_ sequence: Int64, _ pipeline: String, _ line: String) -> HistoryStore.Output.Row {
        let tone = LogTone.classify(line)
        return HistoryStore.Output.Row(sequence: sequence, text: "[synthetic] \(pipeline): \(line)",
            diagnostic: tone == .warning || tone == .failure, pipeline: pipeline, line: line)
    }
    let processingPhase = try payload("MFB_LOG_PHASE", ["schema_version": 1, "phase": "processing"])
    let verificationPhase = try payload("MFB_LOG_PHASE", ["schema_version": 1, "phase": "verification"])
    let diagnosticRows = [
        diagnosticRow(1, "IMG", "[WARN] /synthetic/first.jpg: warning 1"),
        diagnosticRow(2, "IMG", processingPhase),
        diagnosticRow(3, "IMG", "[FAIL] /synthetic/one.jpg: error 1"),
        diagnosticRow(4, "IMG", "ERR: \u{001B}[31m[FAIL] /synthetic/one.jpg: error 1\u{001B}[0m"),
        diagnosticRow(5, "IMG", "[FAIL] /synthetic/two.jpg: error 1"),
        diagnosticRow(6, "VID", "[FAIL] /synthetic/one.jpg: error 1"),
        diagnosticRow(7, "IMG", "[FAIL] /synthetic/one.jpg: error 2"),
        diagnosticRow(8, "IMG", verificationPhase),
        diagnosticRow(9, "IMG", "[FAIL] /synthetic/one.jpg: error 1"),
        diagnosticRow(10, "IMG", "MFB_LOG_PHASE={invalid}"),
        diagnosticRow(11, "IMG", "[FAIL] /synthetic/one.jpg: error 1"),
        HistoryStore.Output.Row(sequence: 12, text: "synthetic unreadable record", diagnostic: true, pipeline: nil, line: nil),
    ]
    let diagnosticPage = HistoryStore.Output(rows: diagnosticRows, total: 100, upper: 100, firstOrdinal: 1, issues: [])
    let groups = diagnosticPage.diagnosticGroups
    try require(groups.count == 9 && groups.reduce(0, { $0 + $1.count }) == 10
                && groups[1].pipeline == "IMG" && groups[1].phase == "processing" && groups[1].count == 2
                && groups[1].firstSequence == 3 && groups[1].lastSequence == 4
                && groups[2].message.contains("two.jpg") && groups[3].pipeline == "VID" && groups[3].phase == nil
                && groups[4].message.contains("error 2") && groups[5].phase == "verification"
                && groups[6].severity == "warning" && groups[6].phase == nil && groups[6].message.contains("{invalid}")
                && groups[7].phase == nil && groups[8].severity == "unreadable",
                "Page diagnostic grouping merged paths, numbers, pipelines, phases, or hid invalid evidence")
    try require(diagnosticPage.total == 100 && diagnosticPage.shown == 12
                && diagnosticPage.text == diagnosticRows.map(\.text).joined(separator: "\n"),
                "Diagnostic grouping changed authoritative pagination or discarded original output")
    let laterPage = HistoryStore.Output(rows: [diagnosticRows[8]], total: 100, upper: 100, firstOrdinal: 9, issues: [])
    try require(laterPage.diagnosticGroups.first?.phase == nil && laterPage.diagnosticGroups.first?.count == 1,
                "A new page guessed its phase or carried diagnostic counts from another page")
    let composedWarning = "[WARN] /synthetic/\u{e9}.jpg", decomposedWarning = "[WARN] /synthetic/e\u{301}.jpg"
    var spellingGroups = HistoryStore.Output.DiagnosticAccumulator()
    for (index, warning) in [composedWarning, decomposedWarning, decomposedWarning].enumerated() {
        spellingGroups.ingest(diagnosticRow(Int64(index + 1), "IMG", warning))
    }
    try require(spellingGroups.groups.map(\.count) == [1, 2] && spellingGroups.occurrences == 3,
                "History merged different UTF-8 source paths or lost a byte-identical repeat")
    let success = try parsed(["SESSION_STARTED", context, summary, completed])
    try require(success.entries.count == 1 && success.entries[0].statusKey == "history.status.completed"
                && success.entries[0].context?.output == nil && success.entries[0].succeededLabel == "2", "Typed history did not retain nullable paths or active counts")
    try require(success.entries[0].configSnapshots.isEmpty && !success.entries[0].configMarkerSeen,
                "Old history invented an effective configuration")
    try require(success.entries[0].summary?.size == nil && success.entries[0].sizeOutcome == localized("result.unknown"),
                "Old history invented a size comparison")
    var sizedSummary = summaryValue
    sizedSummary["size"] = ["scope": "fast_img_converted_this_run", "input_bytes": 1_024, "output_bytes": 512]
    let reduced = try parsed([context, try payload("MFB_HISTORY_SUMMARY", sizedSummary), completed]).entries[0]
    try require(reduced.summary?.size?.input_bytes == 1_024 && reduced.summary?.size?.output_bytes == 512
                && reduced.sizeOutcome == localized("history.space.saved", HistoryEntry.sizeLabel(512)),
                "Exact session bytes or reduction disappeared from history")
    sizedSummary["size"] = ["scope": "fast_img_converted_this_run", "input_bytes": 512, "output_bytes": 1_024]
    let expanded = try parsed([context, try payload("MFB_HISTORY_SUMMARY", sizedSummary), failed]).entries[0]
    try require(expanded.statusKey == "history.status.failed"
                && expanded.sizeOutcome == localized("history.space.increased", HistoryEntry.sizeLabel(512)),
                "Expansion was shown as savings or hid the batch failure")
    sizedSummary["size"] = ["scope": "fast_img_converted_this_run", "input_bytes": 512, "output_bytes": NSNull()]
    let partialSize = try parsed([context, try payload("MFB_HISTORY_SUMMARY", sizedSummary), completed]).entries[0]
    try require(partialSize.summary?.size?.input_bytes == 512 && partialSize.sizeOutcome == localized("result.unknown"),
                "Partial size evidence became a claimed saving")
    for invalidSize in [
        ["scope": "directory_total", "input_bytes": 512, "output_bytes": 256],
        ["scope": "fast_img_converted_this_run", "input_bytes": NSNull(), "output_bytes": NSNull()],
        ["scope": "fast_img_converted_this_run", "input_bytes": -1, "output_bytes": 256],
        ["scope": "fast_img_converted_this_run", "input_bytes": UInt64.max, "output_bytes": 256]
    ] as [[String: Any]] {
        sizedSummary["size"] = invalidSize
        let invalidEvent = try payload("MFB_HISTORY_SUMMARY", sizedSummary)
        let invalid = try parsed([context, invalidEvent, completed]).entries[0]
        try require(invalid.summary?.img.succeeded == 2 && invalid.succeededLabel == "2"
                    && invalid.summary?.size == nil && invalid.summary?.sizeInvalid == true
                    && invalid.sizeOutcome == localized("result.unknown")
                    && invalid.issues.contains(localized("history.space.invalid"))
                    && invalid.statusKey == "history.status.incomplete",
                    "Invalid size evidence erased counts or appeared as a saving")
        let failedInvalid = try parsed([context, invalidEvent, failed]).entries[0]
        try require(failedInvalid.statusKey == "history.status.failed" && failedInvalid.succeededLabel == "2",
                    "Invalid size evidence erased a terminal failure or valid counts")
    }
    sizedSummary["size"] = "malformed"
    let malformedSize = try parsed([context, try payload("MFB_HISTORY_SUMMARY", sizedSummary), failed]).entries[0]
    try require(malformedSize.summary?.sizeInvalid == true && malformedSize.statusKey == "history.status.failed"
                && malformedSize.succeededLabel == "2", "Malformed size erased the summary or final failure")
    var fileFailureWithBadSize = sizedSummary
    var failedImage = media
    failedImage["failed"] = 1
    fileFailureWithBadSize["img"] = failedImage
    let fileFailureSize = try parsed([context, try payload("MFB_HISTORY_SUMMARY", fileFailureWithBadSize), completed]).entries[0]
    try require(fileFailureSize.statusKey == "history.status.file_failures" && fileFailureSize.summary?.img.failed == 1,
                "An auxiliary size issue hid a recorded file failure")
    sizedSummary["size"] = ["scope": "fast_img_converted_this_run", "input_bytes": 1_024, "output_bytes": 512]
    var otherSizeSummary = summaryValue
    otherSizeSummary["size"] = ["scope": "fast_img_converted_this_run", "input_bytes": 1_024, "output_bytes": 600]
    let conflictingSize = try parsed([context, try payload("MFB_HISTORY_SUMMARY", sizedSummary),
                                      try payload("MFB_HISTORY_SUMMARY", otherSizeSummary), failed]).entries[0]
    try require(conflictingSize.summary?.sizeInvalid == true && conflictingSize.summary?.size == nil
                && conflictingSize.succeededLabel == "2" && conflictingSize.statusKey == "history.status.failed",
                "Conflicting size evidence erased counts or a terminal failure")
    sizedSummary["size"] = ["scope": "fast_img_converted_this_run", "input_bytes": 512, "output_bytes": 256]
    sizedSummary["img"] = inactive
    let inactiveSize = try parsed([context, try payload("MFB_HISTORY_SUMMARY", sizedSummary), completed]).entries[0]
    try require(inactiveSize.summary?.sizeInvalid == true && inactiveSize.summary?.size == nil
                && inactiveSize.summary?.vid.active == false,
                "Size evidence without an image run changed media outcomes")
    for (image, video) in [(media, inactive), (inactive, media), (media, media)] {
        var ordinarySummary = summaryValue
        ordinarySummary["img"] = image
        ordinarySummary["vid"] = video
        ordinarySummary["size_invalid"] = false
        for (input, output, outcome) in [
            (1_024 as Any, 512 as Any, localized("history.space.saved", HistoryEntry.sizeLabel(512))),
            (512 as Any, 1_024 as Any, localized("history.space.increased", HistoryEntry.sizeLabel(512))),
            (Int64.max as Any, Int64.max as Any, localized("history.space.unchanged")),
            (512 as Any, NSNull() as Any, localized("result.unknown")),
            (NSNull() as Any, 512 as Any, localized("result.unknown")),
            (NSNull() as Any, NSNull() as Any, localized("result.unknown"))
        ] {
            ordinarySummary["size"] = ["scope": "converted_this_run", "input_bytes": input, "output_bytes": output]
            let ordinary = try parsed([context, try payload("MFB_HISTORY_SUMMARY", ordinarySummary), completed]).entries[0]
            try require(ordinary.summary?.size != nil && ordinary.summary?.sizeInvalid == false
                        && ordinary.statusKey == "history.status.completed" && ordinary.sizeOutcome == outcome
                        && ordinary.summary?.size?.scopeKey == "history.space.converted_scope",
                        "IMG/VID converted bytes were rejected, unknown bytes became zero, or growth became savings")
        }
    }
    var ordinarySummary = summaryValue
    ordinarySummary["img"] = failedImage
    ordinarySummary["failed_files"] = ["/synthetic/failed.jpg"]
    ordinarySummary["size"] = ["scope": "converted_this_run", "input_bytes": 1_024, "output_bytes": 512]
    for invalidFlag in [true, "true", 1, NSNull()] as [Any] {
        ordinarySummary["size_invalid"] = invalidFlag
        for finish in [completed, failed] {
            let invalid = try parsed([context, try payload("MFB_HISTORY_SUMMARY", ordinarySummary), finish]).entries[0]
            try require(invalid.summary?.sizeInvalid == true && invalid.summary?.size == nil
                        && invalid.summary?.img.failed == 1 && invalid.succeededLabel == "2"
                        && invalid.summary?.failed_files == ["/synthetic/failed.jpg"]
                        && invalid.sizeOutcome == localized("result.unknown")
                        && invalid.statusKey == (finish == completed ? "history.status.file_failures" : "history.status.failed"),
                        "An invalid size flag hid file outcomes or terminal failure")
        }
    }
    ordinarySummary = summaryValue
    ordinarySummary["img"] = inactive
    ordinarySummary["size"] = ["scope": "converted_this_run", "input_bytes": NSNull(), "output_bytes": NSNull()]
    let inactiveOrdinary = try parsed([context, try payload("MFB_HISTORY_SUMMARY", ordinarySummary), completed]).entries[0]
    try require(inactiveOrdinary.summary?.sizeInvalid == true && inactiveOrdinary.summary?.size == nil,
                "Converted bytes were accepted without an active pipeline")
    ordinarySummary["vid"] = media
    ordinarySummary["size"] = ["scope": "fast_img_converted_this_run", "input_bytes": 512, "output_bytes": 256]
    let wrongPipeline = try parsed([context, try payload("MFB_HISTORY_SUMMARY", ordinarySummary), completed]).entries[0]
    try require(wrongPipeline.summary?.sizeInvalid == true && wrongPipeline.summary?.size == nil,
                "Fast IMG byte evidence was accepted for a video-only run")
    let imgConfigValue: [String: Any] = ["schema_version": 1, "pipeline": "img", "package_version": "0.12.0",
        "config": ["config_version": 1, "performance": ["mode": "tight"]],
        "sources": ["config_version": "default", "performance.mode": "CLI"]]
    var vidConfigValue = imgConfigValue
    vidConfigValue["pipeline"] = "vid"
    vidConfigValue["config"] = ["config_version": 1, "performance": ["mode": "relaxed"]]
    let imgConfig = try payload("MFB_HISTORY_CONFIG", imgConfigValue)
    let vidConfig = try payload("MFB_HISTORY_CONFIG", vidConfigValue)
    let launchValue: [String: Any] = ["schema_version": 1, "invocation_id": "synthetic-call-1", "pipeline": "img",
        "state": "launch_requested", "program_requested": "/synthetic/worker 界面/img", "program_path": "/synthetic/worker 界面/img",
        "arguments": ["run", "/synthetic/folder with spaces/界面.jpg", "--error-mode", "log-and-continue"],
        "binary": ["scope": "observed_before_launch", "bytes": 123, "blake3": String(repeating: "a", count: 64), "diagnostic": NSNull()]]
    let launch = try payload("MFB_HISTORY_INVOCATION", launchValue)
    var secondLaunchValue = launchValue
    secondLaunchValue["invocation_id"] = "synthetic-call-2"
    secondLaunchValue["pipeline"] = "vid"
    secondLaunchValue["program_requested"] = "/synthetic/vid"
    secondLaunchValue["program_path"] = NSNull()
    secondLaunchValue["binary"] = ["scope": "observed_before_launch", "bytes": NSNull(), "blake3": NSNull(), "diagnostic": "synthetic read denied"]
    let secondLaunch = try payload("MFB_HISTORY_INVOCATION", secondLaunchValue)
    var boundImageValue = imgConfigValue
    boundImageValue["invocation_id"] = "synthetic-call-1"
    boundImageValue["environment"] = [
        "cjxl_timeout_seconds": ["value": 300, "source": "default"],
        "low_memory_requested": ["value": false, "source": "default"]
    ]
    var boundVideoValue = vidConfigValue
    boundVideoValue["invocation_id"] = "synthetic-call-2"
    let boundImage = try payload("MFB_HISTORY_CONFIG", boundImageValue)
    let boundVideo = try payload("MFB_HISTORY_CONFIG", boundVideoValue)
    let launched = try parsed([context, launch, boundImage, secondLaunch, boundVideo, summary, completed]).entries[0]
    try require(launched.invocations.count == 2 && launched.invocationConfigs.count == 2
                && launched.invocationConfigs["synthetic-call-1"]?.pipeline == "img"
                && launched.invocationConfigs["synthetic-call-2"]?.pipeline == "vid"
                && launched.invocations[0].arguments[1] == "/synthetic/folder with spaces/界面.jpg"
                && launched.invocations[1].program_path == nil && launched.invocations[1].binary.bytes == nil
                && launched.invocations[1].binary.diagnostic == "synthetic read denied"
                && launched.succeededLabel == "2" && launched.statusKey == "history.status.completed"
                && ProcessingHistoryPanel.render(launched).contains(localized("history.worker.note")),
                "Worker launch provenance lost exact argv, unknown evidence, configuration binding, or real processing counts")
    let launchBatches = try parsed([context, launch, boundImage, summary, completed, context, secondLaunch, boundVideo, summary, completed])
    let spawnValue: [String: Any] = ["schema_version": 1, "scope": "os_child_process", "invocation_id": "synthetic-call-1",
        "pipeline": "img", "state": "spawned", "pid": 1234, "exit_code": NSNull(), "signal": NSNull()]
    var exitValue = spawnValue
    exitValue["state"] = "exited"
    exitValue["exit_code"] = 7
    let spawn = try payload("MFB_HISTORY_WORKER_EXECUTION", spawnValue)
    let exited = try payload("MFB_HISTORY_WORKER_EXECUTION", exitValue)
    let executed = try parsed([context, launch, spawn, boundImage, exited, summary, failed]).entries[0]
    try require(executed.workerExecutions["synthetic-call-1"]?.count == 2 && executed.succeededLabel == "2"
                && ProcessingHistoryPanel.render(executed).contains(localized("history.worker.execution.exited", "7")),
                "Actual child observations were lost or replaced media counts")
    let unfinishedChild = try parsed([context, launch, spawn, summary, failed]).entries[0]
    try require(ProcessingHistoryPanel.render(unfinishedChild).contains(localized("history.worker.execution.spawned")),
                "Missing exit observation became a fabricated success or current liveness")
    var wrongPID = exitValue
    wrongPID["pid"] = 1235
    var signalValue = exitValue
    signalValue["exit_code"] = NSNull()
    signalValue["signal"] = 15
    let signalled = try parsed([context, launch, spawn, try payload("MFB_HISTORY_WORKER_EXECUTION", signalValue), summary, failed]).entries[0]
    try require(ProcessingHistoryPanel.render(signalled).contains(localized("history.worker.execution.signal", "15")),
                "Signal termination was interpreted as a normal exit")
    for observations in [[exited], [spawn, spawn], [spawn, exited, exited],
                         [spawn, try payload("MFB_HISTORY_WORKER_EXECUTION", wrongPID)]] {
        let invalid = try parsed([context, launch] + observations + [summary, failed]).entries[0]
        try require(invalid.workerExecutionEvidenceInvalid && invalid.workerExecutions.isEmpty && invalid.succeededLabel == "2",
                    "Conflicting process observations became authoritative or hid file outcomes")
    }
    try require(launchBatches.entries[0].invocations.map(\.invocation_id) == ["synthetic-call-1"]
                && launchBatches.entries[1].invocations.map(\.invocation_id) == ["synthetic-call-2"],
                "Worker launch evidence crossed selected-run boundaries")
    try require(success.entries[0].invocations.isEmpty
                && ProcessingHistoryPanel.render(success.entries[0]).contains(localized("history.worker.not_recorded")),
                "Old history fabricated a worker launch receipt")
    let storageValue: [String: Any] = ["schema_version": 1, "scope": "captured_worker_output", "run_id": NSNull(),
        "invocation_id": "synthetic-call-1", "pipeline": "img", "state": "committed", "observed_records": 3,
        "committed_records": 3, "committed_utf8_bytes": 27, "capture_complete": true, "diagnostic": NSNull()]
    let storage = try payload("MFB_HISTORY_OUTPUT_STORAGE", storageValue)
    let stored = try parsed([context, launch, storage, storage, summary, completed]).entries[0]
    try require(stored.outputStorage.count == 1 && stored.invalidOutputStorageInvocations.isEmpty
                && stored.outputStorageText(for: "synthetic-call-1").contains(localized("history.output_storage.committed"))
                && stored.outputStorageText(for: "synthetic-call-1").contains(localized("history.output_storage.counts", "3", "3", "27"))
                && stored.statusKey == "history.status.completed" && stored.succeededLabel == "2" && !stored.hasVerificationFailure,
                "Output storage duplicated observations, changed media outcomes, or lost exact record/byte counts")
    try require(launched.outputStorage.isEmpty && launched.outputStorageText(for: "synthetic-call-1") == localized("history.output_storage.not_recorded")
                && ProcessingHistoryPanel.render(success.entries[0]).contains(localized("history.output_storage.not_recorded")),
                "Old history invented a complete output storage receipt")
    var failedStorageValue = storageValue
    failedStorageValue["invocation_id"] = "synthetic-call-2"
    failedStorageValue["pipeline"] = "vid"
    failedStorageValue["state"] = "failed"
    failedStorageValue["committed_records"] = 2
    failedStorageValue["capture_complete"] = false
    failedStorageValue["diagnostic"] = "synthetic SQLite write failure"
    let failedStorage = try payload("MFB_HISTORY_OUTPUT_STORAGE", failedStorageValue)
    let mixedStorage = try parsed([context, launch, secondLaunch, storage, failedStorage, summary, completed]).entries[0]
    try require(mixedStorage.outputStorage.count == 2 && mixedStorage.issues.isEmpty
                && mixedStorage.statusKey == "history.status.completed" && mixedStorage.succeededLabel == "2"
                && mixedStorage.needsAttention && mixedStorage.statusLabel.contains(localized("history.output_storage.attention"))
                && mixedStorage.searchable.contains("synthetic SQLite write failure")
                && mixedStorage.outputStorageText(for: "synthetic-call-2").contains(localized("history.output_storage.failed"))
                && mixedStorage.outputStorageText(for: "synthetic-call-2").contains(localized("history.output_storage.capture_incomplete"))
                && ProcessingHistoryPanel.render(mixedStorage).contains("synthetic SQLite write failure"),
                "Per-invocation storage failure hid another receipt, its original diagnostic, or changed media verification")
    for observed in [NSNull() as Any, 2 as Any] {
        var recoveredStorageValue = failedStorageValue
        recoveredStorageValue["observed_records"] = observed
        let entry = try parsed([context, secondLaunch, try payload("MFB_HISTORY_OUTPUT_STORAGE", recoveredStorageValue), summary, completed]).entries[0]
        try require(entry.outputStorage["synthetic-call-2"]?.state == "failed" && entry.invalidOutputStorageInvocations.isEmpty,
                    "Counter overflow or later successful writes erased an actual storage failure")
    }
    for diagnostic in ["", String(repeating: "界", count: 16 * 1024 / 3 + 1), NSNull()] as [Any] {
        var invalidDiagnostic = failedStorageValue
        invalidDiagnostic["diagnostic"] = diagnostic
        let entry = try parsed([context, secondLaunch, try payload("MFB_HISTORY_OUTPUT_STORAGE", invalidDiagnostic), summary, completed]).entries[0]
        try require(entry.invalidOutputStorageInvocations.contains("synthetic-call-2"), "Failed storage accepted missing, empty, or oversized diagnostic")
    }
    var incompleteStorageValue = storageValue
    incompleteStorageValue["capture_complete"] = false
    let incompleteStorage = try parsed([context, launch, try payload("MFB_HISTORY_OUTPUT_STORAGE", incompleteStorageValue), summary, completed]).entries[0]
    try require(incompleteStorage.outputStorageText(for: "synthetic-call-1").contains(localized("history.output_storage.committed"))
                && incompleteStorage.needsAttention
                && incompleteStorage.outputStorageText(for: "synthetic-call-1").contains(localized("history.output_storage.capture_incomplete")),
                "Saving received output was confused with collecting every worker output")
    for (key, value) in [("schema_version", 2 as Any), ("scope", "all_runtime_logs"), ("run_id", "other-run"),
                          ("pipeline", "vid"), ("state", "unknown"), ("observed_records", -1), ("observed_records", NSNull()),
                          ("committed_records", 4), ("committed_records", true), ("committed_utf8_bytes", -1),
                          ("capture_complete", 1), ("diagnostic", "unexpected error"), ("unknown_field", true)] {
        var invalidStorage = storageValue
        invalidStorage[key] = value
        let entry = try parsed([context, launch, try payload("MFB_HISTORY_OUTPUT_STORAGE", invalidStorage), storage, summary, completed]).entries[0]
        try require(entry.invalidOutputStorageInvocations.contains("synthetic-call-1")
                    && entry.outputStorageText(for: "synthetic-call-1") == localized("history.output_storage.invalid")
                    && entry.issues.isEmpty && entry.statusKey == "history.status.completed" && entry.succeededLabel == "2",
                    "Invalid storage evidence recovered silently or changed independent media counts")
    }
    for key in ["run_id", "observed_records", "diagnostic"] {
        var missingField = storageValue
        missingField.removeValue(forKey: key)
        let entry = try parsed([context, launch, try payload("MFB_HISTORY_OUTPUT_STORAGE", missingField), summary, completed]).entries[0]
        try require(entry.invalidOutputStorageInvocations.contains("synthetic-call-1"), "Missing nullable receipt field was accepted as explicit evidence")
    }
    var conflictValue = storageValue
    conflictValue["committed_utf8_bytes"] = 28
    let conflictStorage = try parsed([context, launch, secondLaunch, storage,
        try payload("MFB_HISTORY_OUTPUT_STORAGE", conflictValue), storage, failedStorage, summary, completed]).entries[0]
    try require(conflictStorage.invalidOutputStorageInvocations == ["synthetic-call-1"]
                && conflictStorage.outputStorageText(for: "synthetic-call-1") == localized("history.output_storage.invalid")
                && conflictStorage.outputStorageText(for: "synthetic-call-2").contains("synthetic SQLite write failure"),
                "Storage conflict was erased by a later receipt or invalidated an independent invocation")
    let unboundStorage = try parsed([context, storage, launch, summary, completed]).entries[0]
    try require(unboundStorage.unboundOutputStorageInvalid && unboundStorage.outputStorage.isEmpty
                && unboundStorage.statusKey == "history.status.completed"
                && ProcessingHistoryPanel.render(unboundStorage).contains(localized("history.output_storage.unbound")),
                "Unbound storage receipt was attached to a later invocation or changed media status")
    let storageBatches = try parsed([context, launch, storage, summary, completed, context, launch, summary, completed])
    try require(storageBatches.entries[0].outputStorage.count == 1 && storageBatches.entries[1].outputStorage.isEmpty,
                "Output storage receipts crossed run boundaries")
    func withStorageRun(_ event: String) throws -> String {
        let separator = event.firstIndex(of: "=")!
        var object = try JSONSerialization.jsonObject(with: Data(event[event.index(after: separator)...].utf8)) as! [String: Any]
        object["run_id"] = "synthetic-storage-run"
        return try payload(String(event[..<separator]), object)
    }
    let identifiedStorage = try parsed([context, launch, storage, summary, completed].map { try withStorageRun($0) }).entries[0]
    try require(identifiedStorage.outputStorage["synthetic-call-1"]?.run_id == "synthetic-storage-run"
                && identifiedStorage.invalidOutputStorageInvocations.isEmpty && identifiedStorage.issues.isEmpty,
                "An exact run/invocation/pipeline storage binding was rejected")
    var wrongBindingValue = boundVideoValue
    wrongBindingValue["invocation_id"] = "synthetic-call-1"
    for invalidSequence in [[launch, launch], [launch, boundImage, boundImage], [launch, imgConfig],
                             [launch, try payload("MFB_HISTORY_CONFIG", wrongBindingValue)], [boundImage]] {
        let invalid = try parsed([context] + invalidSequence + [summary, failed]).entries[0]
        try require(!invalid.issues.isEmpty && invalid.succeededLabel == "2" && invalid.statusKey == "history.status.failed"
                    && (invalid.invocationEvidenceInvalid || invalid.configEvidenceInvalid),
                    "Duplicate, missing or mismatched launch binding replaced real counts or appeared trustworthy")
    }
    for (key, value) in [("schema_version", 2 as Any), ("state", "spawned"), ("invocation_id", ""),
                          ("arguments", Array(repeating: "x", count: 4097)), ("arguments", [String(repeating: "x", count: 256 * 1024 + 1)]),
                          ("arguments", ["invalid\0argument"]), ("program_path", "relative/img")] {
        var invalidLaunch = launchValue
        invalidLaunch[key] = value
        let invalid = try parsed([context, try payload("MFB_HISTORY_INVOCATION", invalidLaunch), summary, completed]).entries[0]
        try require(invalid.invocationEvidenceInvalid && invalid.invocations.isEmpty && invalid.succeededLabel == "2",
                    "Malformed worker provenance was accepted or changed processing counts")
    }
    let withConfigs = try parsed([context, imgConfig, imgConfig, vidConfig, summary, completed])
    let configEntry = withConfigs.entries[0]
    let shownValues = try JSONSerialization.jsonObject(with: Data(configEntry.configSnapshots[0].values.utf8)) as? [String: Any]
    let shownSources = try JSONSerialization.jsonObject(with: Data(configEntry.configSnapshots[0].sources.utf8)) as? [String: String]
    try require(configEntry.configInvocationCount == 3 && configEntry.configSnapshots.count == 2
                && configEntry.configSnapshots.map(\.pipeline) == ["img", "vid"]
                && ((shownValues?["performance"] as? [String: Any])?["mode"] as? String) == "tight"
                && shownSources?["performance.mode"] == "CLI"
                && configEntry.succeededLabel == "2" && configEntry.statusKey == "history.status.completed",
                "Child configuration snapshots changed media counts or lost distinct invocations")
    let configBatches = try parsed([context, imgConfig, summary, completed, context, vidConfig, summary, completed])
    try require(configBatches.entries.count == 2 && configBatches.entries[0].configSnapshots.map(\.pipeline) == ["img"]
                && configBatches.entries[1].configSnapshots.map(\.pipeline) == ["vid"],
                "Effective configurations crossed batch boundaries")
    let invalidConfigs: [[String: Any]] = [
        ["schema_version": 1, "pipeline": "img", "package_version": "0.12.0", "sources": [:]],
        ["schema_version": 1, "pipeline": "other", "package_version": "0.12.0", "config": [:], "sources": [:]],
        ["schema_version": 1, "pipeline": "img", "package_version": 12, "config": [:], "sources": [:]],
        ["schema_version": 1, "pipeline": "img", "package_version": "0.12.0", "config": [], "sources": [:]],
        ["schema_version": 1, "pipeline": "img", "package_version": "0.12.0", "config": [:], "sources": ["mode": 1]],
        ["schema_version": 2, "pipeline": "img", "package_version": "0.12.0", "config": [:], "sources": [:]],
    ]
    for invalidConfig in invalidConfigs {
        let invalidEvent = try payload("MFB_HISTORY_CONFIG", invalidConfig)
        let history = try parsed([context, imgConfig, invalidEvent, summary, completed])
        try require(history.entries[0].statusKey == "history.status.incomplete"
                    && history.entries[0].configSnapshots.count == 1
                    && history.entries[0].configInvocationCount == 1
                    && history.entries[0].summary?.img.succeeded == 2,
                    "Invalid config evidence erased a valid snapshot or processor counts")
    }
    let malformedConfig = try parsed([context, imgConfig, "MFB_HISTORY_CONFIG={", summary, failed])
    try require(malformedConfig.entries[0].configEvidenceInvalid
                && malformedConfig.entries[0].statusKey == "history.status.failed"
                && malformedConfig.entries[0].configSnapshots.count == 1
                && malformedConfig.entries[0].summary?.img.succeeded == 2,
                "Malformed config hid the batch failure, captured configuration or media counts")
    var configSequence = [context]
    for index in 0...HistoryStore.maximumConfigSnapshots {
        var distinct = imgConfigValue
        distinct["package_version"] = "0.12.\(index)"
        configSequence.append(try payload("MFB_HISTORY_CONFIG", distinct))
    }
    configSequence += [summary, completed]
    let limitedConfigs = try parsed(configSequence).entries[0]
    try require(limitedConfigs.configEvidenceInvalid
                && limitedConfigs.configSnapshots.count == HistoryStore.maximumConfigSnapshots
                && limitedConfigs.configInvocationCount == HistoryStore.maximumConfigSnapshots + 1
                && limitedConfigs.succeededLabel == "2", "Snapshot limit changed processor counts or concealed truncation")
    var oversizedConfigValue = imgConfigValue
    oversizedConfigValue["config"] = ["long": String(repeating: "x", count: HistoryStore.maximumConfigBytes)]
    let oversizedConfig = try parsed([context, try payload("MFB_HISTORY_CONFIG", oversizedConfigValue), summary, completed])
    try require(oversizedConfig.entries[0].configEvidenceInvalid && oversizedConfig.entries[0].configSnapshots.isEmpty,
                "Oversized effective configuration escaped the history display bound")
    let failure = try parsed([context, summary, failed])
    try require(failure.entries[0].statusKey == "history.status.failed" && failure.entries[0].succeededLabel == "2",
                "Converted items hid a final session failure")
    var mixedMedia = media
    mixedMedia["failed"] = 1
    mixedMedia["exit_code"] = 1
    var mixedSummary = summaryValue
    mixedSummary["img"] = mixedMedia
    mixedSummary["failed_files"] = ["/synthetic/failed.jpg"]
    let mixedEvent = try payload("MFB_HISTORY_SUMMARY", mixedSummary)
    let fastContext = try payload("MFB_HISTORY_CONTEXT", ["schema_version": 1, "inputs": ["/synthetic/input"],
        "output": "/synthetic/output", "mode": "fast-img", "dry_run": false, "in_place": false, "shortest_path": false])
    let fileFailureFinish = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "outcome": "failed", "error": "fast-img exited with code 1"])
    let preservedReceipt: [String: Any] = ["schema_version": 1, "has_warnings": false, "issue_count": 0,
        "source_count": 4, "optimized_count": 2, "skipped_count": 1, "failed_count": 1,
        "source_remaining_count": 1, "verified_deleted_count": 2, "count_status": "MATCH",
        "source_path": "/synthetic/input", "output_path": "/synthetic/output",
        "failed_sources_verified": 1, "primary_cleanup_complete": true]
    let preservedEvent = try payload("MFB_HISTORY_VERIFICATION", preservedReceipt)
    do {
        func bound(_ name: String, _ fields: [String: Any]) throws -> String {
            var fields = fields
            fields["run_id"] = "synthetic-cleanup-run"
            return try payload(name, fields)
        }
        let gifContext = try bound("MFB_HISTORY_CONTEXT", ["schema_version": 1, "inputs": ["/synthetic/input"],
            "mode": "fast-vid-gif", "dry_run": false, "in_place": false, "shortest_path": false])
        let gifLaunch = try bound("MFB_HISTORY_INVOCATION", launchValue.merging(["arguments": [
            "fast-img", "--strategy", "gif", "--recursive", "--", "/synthetic/input"
        ]]) { _, new in new })
        let gifExit = try bound("MFB_HISTORY_WORKER_EXECUTION", exitValue.merging(["exit_code": 1]) { _, new in new })
        let gifSpawn = try bound("MFB_HISTORY_WORKER_EXECUTION", spawnValue)
        let inspectionCounts: [String: Any] = ["active": true, "succeeded": 0, "failed": 1,
            "skipped": 2, "ignored": 1, "unprocessed": 0, "exit_code": 1]
        let inactiveMedia: [String: Any] = ["active": false]
        let gifFinish = try bound("MFB_HISTORY_FINISHED", ["schema_version": 1, "outcome": "failed",
            "completed_with_file_errors": true, "error": "synthetic GIF failed to decode"])
        for key in ["vid", "img"] {
            let gifCounts = try bound("MFB_HISTORY_SUMMARY", summaryValue.merging([
                "img": key == "img" ? inspectionCounts : inactiveMedia,
                "vid": key == "vid" ? inspectionCounts : inactiveMedia
            ]) { _, new in new })
            let inspection = try parsed([gifContext, gifLaunch, gifSpawn, gifExit, gifCounts, gifFinish]).entries[0]
            try require(inspection.statusKey == "history.status.file_failures" && inspection.statusColor == .systemOrange
                && inspection.mediaForDisplay.first(where: { $0.0 == "vid" })?.1?.skipped == 2
                && inspection.ignoredByImageWorker == 1 && inspection.needsAttention,
                "History lost the logical VID outcomes of a local GIF check")
            let unconfirmedGIF = try parsed([gifContext, gifLaunch, gifSpawn, gifCounts, gifFinish]).entries[0]
            try require(unconfirmedGIF.statusKey == "history.status.failed" && unconfirmedGIF.statusColor == .systemRed,
                "History called a local GIF check complete without an observed worker exit")
        }
        let mixedGIFCounts = try bound("MFB_HISTORY_SUMMARY", summaryValue.merging([
            "img": inspectionCounts, "vid": inspectionCounts
        ]) { _, new in new })
        let mixedGIF = try parsed([gifContext, gifLaunch, gifSpawn, gifExit, mixedGIFCounts, gifFinish]).entries[0]
        try require(!mixedGIF.localOriginalInspectionWithFileErrors && mixedGIF.statusKey == "result.unconfirmed",
            "History treated conflicting VID/IMG count records as a pure VID session")
        let cleanupContext = try bound("MFB_HISTORY_CONTEXT", ["schema_version": 1, "inputs": ["/synthetic/input"],
            "output": "/synthetic/output", "mode": "fast-img", "dry_run": false, "in_place": false, "shortest_path": true])
        let cleanup: [String: Any] = ["schema_version": 1, "output_path": "/synthetic/output", "outcome": "residual",
            "removed_files": 2, "already_absent_files": 1, "pruned_directories": 0, "error": NSNull()]
        let event = try bound("MFB_HISTORY_OUTPUT_CLEANUP", cleanup)
        var verificationBlocked = cleanup
        verificationBlocked["outcome"] = "verification_blocked"
        verificationBlocked["removed_files"] = NSNull()
        verificationBlocked["already_absent_files"] = NSNull()
        verificationBlocked["pruned_directories"] = NSNull()
        let blockedEvent = try bound("MFB_HISTORY_OUTPUT_CLEANUP", verificationBlocked)
        let unavailableFinish: [String: Any] = ["schema_version": 1, "outcome": "failed",
            "error": "synthetic unavailable verification", "verification_unavailable": "checkpoint"]
        let unavailable = try bound("MFB_HISTORY_FINISHED", unavailableFinish)
        let unavailableEntry = try parsed([cleanupContext, blockedEvent, unavailable]).entries[0]
        try require(unavailableEntry.independentVerificationUnavailable == .checkpoint
                    && unavailableEntry.statusKey == "result.independent_verification.title"
                    && unavailableEntry.statusColor == .systemOrange
                    && ProcessingHistoryPanel.render(unavailableEntry, privacy: true).contains(IndependentVerificationUnavailable.checkpoint.label),
                    "Cold history lost the controlled independent verification cause")
        for terminal in [["verification_unavailable": "unknown"], ["outcome": "completed"], ["run_id": "another-run"]] {
            let invalid = try payload("MFB_HISTORY_FINISHED", ["run_id": "synthetic-cleanup-run"]
                .merging(unavailableFinish) { _, latest in latest }.merging(terminal) { _, latest in latest })
            let entry = try parsed([cleanupContext, blockedEvent, invalid]).entries[0]
            try require(entry.independentVerificationUnavailable == nil && !entry.issues.isEmpty,
                        "Cold history accepted an invalid independent verification cause")
        }
        let noCleanup = try parsed([cleanupContext, unavailable]).entries[0]
        try require(noCleanup.independentVerificationUnavailable == nil,
                    "Unavailable verification lacked a corresponding cleanup observation")
        let end = try bound("MFB_HISTORY_FINISHED", ["schema_version": 1, "outcome": "completed", "error": NSNull()])
        let cleanupFixture = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: cleanupFixture, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: cleanupFixture) }
        let source = cleanupFixture.appendingPathComponent("source\n映像")
        let output = cleanupFixture.appendingPathComponent("working-copy")
        let recoveryContext = try bound("MFB_HISTORY_CONTEXT", [
            "schema_version": 1, "inputs": [source.path], "output": output.path, "mode": "fast-img",
            "dry_run": false, "in_place": false, "shortest_path": true, "retry": true,
        ])
        let recovery: [String: Any] = [
            "schema_version": 1, "source_path": source.path, "output_path": output.path, "strategy": "jxl",
            "checkpoint_blake3": String(repeating: "a", count: 64), "outcome": "residual", "verified": true,
        ]
        let recoveryEvent = try bound("MFB_HISTORY_PHOTOS_CLEANUP_RECOVERY", recovery)
        let recoveryOutput = try bound("MFB_HISTORY_OUTPUT_CLEANUP", cleanup.merging(["output_path": output.path]) { _, new in new })
        let recoveryVerification = try bound("MFB_HISTORY_VERIFICATION", preservedReceipt.merging([
            "source_path": source.path, "output_path": output.path,
            "source_remaining_count": 0, "skipped_count": 0, "failed_count": 0, "failed_sources_verified": NSNull(),
        ]) { _, new in new })
        let recoveryEntry = try parsed([recoveryContext, recoveryVerification, recoveryOutput, recoveryEvent, end]).entries[0]
        try require(recoveryEntry.statusKey == "cleanup.recovery.residual" && recoveryEntry.statusColor == .systemOrange
                    && recoveryEntry.succeededLabel != "2" && recoveryEntry.cleanupRecoverySelection?.sourceDirectory == source.path,
                    "Recovery-only history lost cleanup status or counted earlier media as new")
        try MainActor.assumeIsolated {
            try ProcessingHistoryPanel(directory: fixtureURL.deletingLastPathComponent())
                .validateCleanupActionForSelfTest(recoveryEntry)
        }
        let ordinaryContext = try bound("MFB_HISTORY_CONTEXT", [
            "schema_version": 1, "inputs": [source.path], "output": NSNull(), "mode": "fast-img",
            "dry_run": false, "in_place": false, "shortest_path": true,
        ])
        let ordinaryInvocation = try bound("MFB_HISTORY_INVOCATION", launchValue.merging(["arguments": [
            "fast-img", source.path, "--output", output.path, "--shortest-path", "--strategy", "jxl",
        ]]) { _, new in new })
        let noEligibleDelivery = try bound("MFB_HISTORY_FAST_IMG_RESULT", [
            "schema_version": 1, "source_directory": source.deletingLastPathComponent().path, "output_directory": output.path,
            "discovery_outcome": "no_eligible_sources", "succeeded": 0, "skipped": 0, "ignored": 1, "failed": 0,
            "unprocessed": 0, "encoded": 0, "photos_verified": 0, "source_retained": 0, "failed_sources_retained": 0,
            "failed_sources_verified": 0, "failed_source_verification_error": NSNull(), "retention_unknown_reason": NSNull(),
            "primary_cleanup_complete": false, "primary_verification_complete": false, "retained_only_complete": false,
            "photos_delivery_deferred": false, "finalization_error": NSNull(),
        ])
        let noCleanupEvent = try bound("MFB_HISTORY_OUTPUT_CLEANUP", verificationBlocked.merging([
            "output_path": output.path, "outcome": "not_requested",
        ]) { _, new in new })
        let noEligibleSummary = try bound("MFB_HISTORY_SUMMARY", summaryValue.merging(["img": [
            "active": true, "succeeded": 0, "skipped": 0, "ignored": 1, "failed": 0, "unprocessed": 0, "exit_code": 0,
        ]]) { _, new in new })
        let discoveryEvents = try [ordinaryContext, ordinaryInvocation, bound("MFB_HISTORY_WORKER_EXECUTION", spawnValue),
            bound("MFB_HISTORY_WORKER_EXECUTION", exitValue.merging(["exit_code": 0]) { _, new in new }),
            noEligibleDelivery]
        let noEligible = try parsed(discoveryEvents + [noCleanupEvent, noEligibleSummary, end]).entries[0]
        let missingCleanup = try parsed(discoveryEvents + [noEligibleSummary, end]).entries[0]
        try require(noEligible.statusKey == "result.no_eligible_sources" && !noEligible.needsAttention
                    && noEligible.cleanupRecoverySelection == nil && missingCleanup.statusKey == "result.unconfirmed",
                    "A no-op single-file scan lost its parent-scoped receipt or claimed unobserved cleanup")
        let ordinaryDeliveryFields: [String: Any] = [
            "schema_version": 1, "source_directory": source.path, "output_directory": output.path,
            "succeeded": 2, "skipped": 0, "ignored": 1, "failed": 0, "unprocessed": 0, "encoded": 2,
            "photos_verified": 2, "source_retained": 0, "primary_cleanup_complete": true,
            "primary_verification_complete": true, "photos_delivery_deferred": false,
            "failed_sources_retained": 0, "failed_sources_verified": 0, "failed_source_verification_error": NSNull(),
            "retention_unknown_reason": NSNull(), "finalization_error": NSNull(),
        ]
        do {
            let diskFailure = "persist final Gate 2 failure; preceding failure: Cannot commit Fast IMG state; prior committed task retained: database or disk is full: Error code 13: database or disk is full"
            let counts: [String: Any] = ["active": true, "succeeded": 0, "skipped": 0, "ignored": 0,
                "failed": 0, "unprocessed": 1, "exit_code": 2]
            let summary = try bound("MFB_HISTORY_SUMMARY", summaryValue.merging(["img": counts]) { _, new in new })
            let exit = try bound("MFB_HISTORY_WORKER_EXECUTION", exitValue.merging(["exit_code": 2]) { _, new in new })
            let finish = try bound("MFB_HISTORY_FINISHED", ["schema_version": 1, "outcome": "failed", "error": "fast-img exited with code 2"])
            func failure(_ reason: String, launch: String, target: String, outcome: String = "verification_blocked") throws -> HistoryEntry {
                let delivery = try bound("MFB_HISTORY_FAST_IMG_RESULT", ordinaryDeliveryFields.merging([
                    "succeeded": 0, "ignored": 0, "unprocessed": 1, "encoded": 1, "photos_verified": 1,
                    "source_retained": 1, "primary_cleanup_complete": false, "primary_verification_complete": false,
                    "finalization_error": reason,
                ]) { _, new in new })
                let cleanup = try bound("MFB_HISTORY_OUTPUT_CLEANUP", verificationBlocked.merging([
                    "output_path": target, "outcome": outcome,
                ]) { _, new in new })
                return try parsed([ordinaryContext, launch, bound("MFB_HISTORY_WORKER_EXECUTION", spawnValue), exit,
                    delivery, cleanup, summary, finish]).entries[0]
            }
            let failed = try failure(diskFailure, launch: ordinaryInvocation, target: output.path)
            for privacy in [false, true] {
                let details = ProcessingHistoryPanel.render(failed, privacy: privacy)
                try require(failed.statusKey == "history.status.failed" && !failed.outputCleanupInvalid && failed.cleanupRecoverySelection == nil
                    && details.contains(localized("result.delivery_storage_full"))
                    && details.contains(localized("result.independent_delivery_facts", "1", "1", "1"))
                    && details.contains(localized("cleanup.outcome.verification_blocked"))
                    && details.contains(diskFailure) != privacy,
                    "Reopened history lost a bound state failure, its independent counts, or its blocked cleanup")
            }
            let wrongLaunch = try bound("MFB_HISTORY_INVOCATION", launchValue.merging(["arguments": [
                "fast-img", source.path, "--output", output.path + "-other", "--shortest-path", "--strategy", "jxl",
            ]]) { _, new in new })
            for invalid in try [failure("/synthetic/database or disk is full", launch: ordinaryInvocation, target: output.path),
                failure(diskFailure, launch: wrongLaunch, target: output.path),
                failure(diskFailure, launch: ordinaryInvocation, target: output.path + "-other"),
                failure(diskFailure, launch: ordinaryInvocation, target: output.path, outcome: "already_absent")] {
                try require(invalid.outputCleanupInvalid && invalid.cleanupRecoverySelection == nil
                    && !ProcessingHistoryPanel.render(invalid, privacy: true).contains(localized("result.delivery_storage_full")),
                    "A path or conflicting observation was accepted as a storage failure or cleanup proof")
            }
        }
        let ordinaryDelivery = try bound("MFB_HISTORY_FAST_IMG_RESULT", ordinaryDeliveryFields)
        let oneFile = try bound("MFB_HISTORY_FAST_IMG_RESULT", ordinaryDeliveryFields.merging([
            "source_directory": source.deletingLastPathComponent().path, "succeeded": 1, "ignored": 0,
            "encoded": 1, "photos_verified": 1,
        ]) { _, new in new })
        let oneProof = preservedReceipt.merging(["source_path": source.path, "output_path": output.path,
            "source_count": 1, "optimized_count": 1, "failed_count": 0, "skipped_count": 0,
            "source_remaining_count": 0, "failed_sources_verified": NSNull(), "count_status": "MATCH",
            "has_warnings": false, "issue_count": 0]) { _, new in new }
        let oneEvents = Array(discoveryEvents.dropLast()) + [oneFile]
        for (replacement, accepts): ([String: Any], Bool) in [([:], true),
            (["source_path": source.deletingLastPathComponent().appendingPathComponent("sibling.png").path], false),
            (["output_path": output.path + "-other"], false), (["issue_count": 1], false)] {
            let proof = try bound("MFB_HISTORY_VERIFICATION", oneProof.merging(replacement) { _, new in new })
            let entry = try parsed(oneEvents + [proof, end]).entries[0]
            try require(entry.fastDeliveryInvalid != accepts && entry.fastDeliveries.count == (accepts ? 1 : 0),
                        "Single-file history failed to bind the selected source and output to the independent verifier")
        }
        let ordinary = try parsed([ordinaryContext, ordinaryInvocation, ordinaryDelivery, recoveryVerification,
                                   recoveryOutput, end]).entries[0]
        try require(ordinary.cleanupRecoverySelection == recoveryEntry.cleanupRecoverySelection,
                    "An ordinary completed Photos delivery could not resume its exact saved working copy")
        let failedCleanupOutput = try bound("MFB_HISTORY_OUTPUT_CLEANUP", cleanup.merging([
            "output_path": output.path, "outcome": "failed", "error": "synthetic unlink failure",
        ]) { _, new in new })
        let failedCleanupEnd = try bound("MFB_HISTORY_FINISHED",
            ["schema_version": 1, "outcome": "failed", "error": "synthetic unlink failure"])
        let failedCleanupEntry = try parsed([ordinaryContext, ordinaryInvocation, ordinaryDelivery, recoveryVerification,
                                             failedCleanupOutput, failedCleanupEnd]).entries[0]
        try require(failedCleanupEntry.cleanupRecoverySelection == recoveryEntry.cleanupRecoverySelection,
                    "A later cleanup failure made a fully delivered Photos task unavailable for recovery")
        try require(validFastImgCleanupPath("/private/tmp")
                    && validFastImgCleanupPath("/synthetic/.\u{301}")
                    && !["/", "/synthetic/", "/synthetic//fixture", "/synthetic/./fixture", "/synthetic/../fixture",
                         "relative", "/synthetic/\0fixture"].contains(where: validFastImgCleanupPath),
                    "Cleanup path syntax depended on URL standardization or accepted traversal")
        try FileManager.default.createDirectory(at: source, withIntermediateDirectories: false)
        let sourceReturned = try parsed([recoveryContext, recoveryVerification, recoveryOutput, recoveryEvent, end]).entries[0]
        try require(sourceReturned.statusKey == "cleanup.recovery.residual" && sourceReturned.cleanupRecoverySelection == nil,
                    "A restored source invalidated its saved cleanup receipt or remained actionable")
        try FileManager.default.removeItem(at: source)
        try FileManager.default.createSymbolicLink(at: source, withDestinationURL: output)
        try require(recoveryEntry.cleanupRecoverySelection == nil && ordinary.cleanupRecoverySelection == nil,
                    "An absent destination made a source symlink recoverable")
        try FileManager.default.removeItem(at: source)
        for invalidEvents in [
            [recoveryContext, recoveryOutput, recoveryEvent, end],
            [recoveryContext, recoveryVerification, recoveryOutput, recoveryEvent, recoveryEvent, end],
            [recoveryContext, recoveryVerification, recoveryOutput, try bound("MFB_HISTORY_PHOTOS_CLEANUP_RECOVERY",
                recovery.merging(["outcome": "removed"]) { _, new in new }), end],
        ] {
            let invalid = try parsed(invalidEvents).entries[0]
            try require(invalid.statusKey == "cleanup.recovery.unconfirmed" && invalid.cleanupRecoverySelection == nil,
                        "Incomplete or contradictory cleanup recovery became actionable")
        }

        let events = [cleanupContext, event, event, try bound("MFB_HISTORY_VERIFICATION", preservedReceipt),
            try bound("MFB_HISTORY_SUMMARY", mixedSummary), end]
        let entry = try parsed(events).entries[0]
        let inventoryGroups: [[String: Any]] = [
            ["category": "regenerable_owned", "files": 1, "bytes": 13,
                "sample": ["nested/private-inventory.fixture"], "sample_truncated": false],
            ["category": "recovery_protected", "files": 1, "bytes": 17,
                "sample": ["nested/protected.fixture"], "sample_truncated": false],
            ["category": "unknown", "files": 2, "bytes": 21, "sample": [], "sample_truncated": true],
        ]
        let inventoryPath = "/synthetic/output"
        let current: [String: Any] = ["schema_version": 1, "kind": "fast_img_cleanup_inventory",
            "output_path": inventoryPath, "state": "observed", "reason": NSNull(), "categories": inventoryGroups,
            "directories": 1, "symlinks": 1, "other_entries": 0]
        func inventory(_ changes: [String: Any] = [:]) throws -> CurrentCleanupInventory {
            let data = try JSONSerialization.data(withJSONObject: current.merging(changes) { _, new in new })
            return try CurrentCleanupInventory.decode(data, output: inventoryPath)
        }
        let inventoryFixture = try inventory()
        let adjacent = try inventory(["adjacent_candidates": ["state": "observed", "roots": 2,
                                      "regular_files": 3, "logical_bytes": 45]])
        try require(adjacent.detail(privacy: true).contains(localized("cleanup.inventory.adjacent", "2", "3", "45")),
                    "Unbound adjacent candidates lost their separate logical size")
        let absent = try inventory(["state": "absent", "categories": inventoryGroups.map {
            ["category": $0["category"]!, "files": 0, "bytes": 0, "sample": [], "sample_truncated": false] as [String: Any]
        }, "directories": 0, "symlinks": 0, "other_entries": 0,
            "adjacent_candidates": ["state": "observed", "roots": 1, "regular_files": 1, "logical_bytes": 7]])
        try require(absent.detail(privacy: true) == localized("cleanup.inventory.absent") + "\n\n"
                    + localized("cleanup.inventory.adjacent", "1", "1", "7"), "Absent output hid adjacent staging observations")
        try require((try? inventory(["adjacent_candidates": ["state": "observed", "roots": 0,
                                  "regular_files": 1, "logical_bytes": 45]])) == nil,
                    "Accepted adjacent file bytes without an observed staging directory")
        let privateInventory = inventoryFixture.detail(privacy: true)
        let owned = localized("cleanup.inventory.category.regenerable_owned")
        try require(privateInventory.contains(localized("cleanup.inventory.group", owned, "1", "13"))
                    && !privateInventory.contains("private-inventory.fixture"),
                    "Current cleanup inventory lost counts or disclosed private paths")
        try MainActor.assumeIsolated {
            try ProcessingHistoryPanel(directory: fixtureURL.deletingLastPathComponent())
                .validateCleanupForSelfTest(entry, inventory: inventoryFixture)
        }
        let unknownInventory = try inventory(["state": "unknown", "reason": "directory_changed", "categories": [],
            "directories": NSNull(), "symlinks": NSNull(), "other_entries": NSNull()])
        try require(unknownInventory.detail(privacy: true) == localized("cleanup.inventory.reason.directory_changed"),
                    "An unknown current inventory invented counts or lost its controlled reason")
        var invalidPaths = inventoryGroups
        invalidPaths[0]["sample"] = ["../outside.fixture"]
        var duplicatePaths = inventoryGroups
        duplicatePaths[1]["sample"] = inventoryGroups[0]["sample"]
        for invalid in [["output_path": "/synthetic/other-output"], ["state": "absent"], ["directories": 16_384],
                        ["categories": invalidPaths], ["categories": duplicatePaths]] as [[String: Any]] {
            try require((try? inventory(invalid)) == nil, "Current inventory accepted mismatched or unsafe evidence")
        }
        try require(entry.outputCleanups.count == 1 && !entry.outputCleanupInvalid && entry.summary?.img.succeeded == 2
                    && entry.outputCleanups[0].removed_files == 2
                    && ProcessingHistoryPanel.render(entry).contains(localized("cleanup.outcome.residual")),
                    "Output cleanup observations inflated counts or lost their separate historical status")
        let historicalName = "MFB_HISTORY_HISTORICAL_OUTPUT_CLEANUP"
        let historicalPath = "/synthetic/older-private-working-copy"
        var historical: [String: Any] = ["schema_version": 1, "current_output": "/synthetic/output",
            "entries": [["output_path": historicalPath, "outcome": "retained_recovery",
                         "regular_files": 2, "regular_bytes": 41]], "omitted": 0, "enumeration_failed": false,
            "source_absent": false]
        let historyWithOlderOutput = try parsed([cleanupContext, event, try bound(historicalName, historical), end]).entries[0]
        try require(historyWithOlderOutput.historicalOutputCleanup?.entries.count == 1
                    && historyWithOlderOutput.outputCleanups.count == 1
                    && ProcessingHistoryPanel.render(historyWithOlderOutput).contains(historicalPath)
                    && !ProcessingHistoryPanel.render(historyWithOlderOutput, privacy: true).contains(historicalPath)
                    && ProcessingHistoryPanel.render(historyWithOlderOutput, privacy: true)
                        .contains(localized("cleanup.historical.counts", "2", "41")),
                    "Historical cleanup did not preserve current receipts or protect paths")
        historical["current_output"] = "/synthetic/unrelated-output"
        let unboundOlderOutput = try parsed([cleanupContext, event, try bound(historicalName, historical), end]).entries[0]
        try require(unboundOlderOutput.historicalOutputCleanupInvalid && unboundOlderOutput.historicalOutputCleanup == nil
                    && unboundOlderOutput.outputCleanups.count == 1 && !unboundOlderOutput.outputCleanupInvalid,
                    "Unbound historical cleanup affected the current cleanup receipt")
        let observed: [String: Any] = ["state": "observed", "regular_files": 1, "regular_bytes": 41,
            "directories": 1, "symlinks": 0, "other_entries": 0, "error": NSNull(),
            "sample": [["relative_path": "folder/private-residual.fixture", "kind": "regular_file"]],
            "sample_truncated": true]
        var measured = cleanup
        measured["residual_inventory"] = observed
        let measuredEntry = try parsed([cleanupContext, try bound("MFB_HISTORY_OUTPUT_CLEANUP", measured), end]).entries[0]
        let measuredReceipt = measuredEntry.outputCleanups.first
        let full = measuredReceipt?.detailText ?? ""
        let privateText = measuredReceipt?.detailText(privacy: true) ?? ""
        let cleanupLog = "ERR: " + (try payload("MFB_OUTPUT_CLEANUP", measured))
        try require(!measuredEntry.outputCleanupInvalid
                    && full.contains("private-residual.fixture") && full.contains(localized("cleanup.residual.sample_truncated"))
                    && privateText.contains(localized("cleanup.residual.counts", "1", "41", "1", "0", "0"))
                    && !privateText.contains("private-residual.fixture")
                    && OutputCleanupReceipt.privateLogDetail(cleanupLog) == privateText
                    && measuredReceipt?.recordedObject["residual_inventory"] != nil,
                    "Residual inventory was lost or exposed outside the full cleanup detail")
        var unknown = observed
        unknown["state"] = "unknown"
        for key in ["regular_files", "regular_bytes", "directories", "symlinks", "other_entries"] {
            unknown[key] = NSNull()
        }
        unknown["sample"] = []
        unknown["sample_truncated"] = false
        unknown["error"] = "inspection_failed"
        measured["residual_inventory"] = unknown
        let unknownEntry = try parsed([cleanupContext, try bound("MFB_HISTORY_OUTPUT_CLEANUP", measured), end]).entries[0]
        try require(unknownEntry.outputCleanups.first?.detailText.contains(localized("cleanup.residual.unknown")) == true,
                    "Unknown residual inventory invented a measurement")
        var invalidInventory = observed
        invalidInventory["sample"] = [["relative_path": "../outside", "kind": "regular_file"]]
        measured["residual_inventory"] = invalidInventory
        let invalidInventoryEntry = try parsed([cleanupContext, try bound("MFB_HISTORY_OUTPUT_CLEANUP", measured), end]).entries[0]
        try require(invalidInventoryEntry.outputCleanupInvalid && invalidInventoryEntry.outputCleanups.isEmpty,
                    "Residual inventory accepted an unsafe sample path")
        measured["residual_inventory"] = observed
        measured["outcome"] = "removed"
        let inconsistentInventory = try parsed([cleanupContext, try bound("MFB_HISTORY_OUTPUT_CLEANUP", measured), end]).entries[0]
        try require(inconsistentInventory.outputCleanupInvalid && inconsistentInventory.outputCleanups.isEmpty,
                    "A removed directory accepted a residual inventory")
        let noFailures = try parsed([cleanupContext, event, try bound("MFB_HISTORY_SUMMARY", summaryValue), end]).entries[0]
        try require(noFailures.statusKey == "history.status.completed" && noFailures.needsAttention
                    && noFailures.succeededLabel == "2" && noFailures.statusLabel.contains(localized("cleanup.attention.short"))
                    && noFailures.searchable.contains(localized("cleanup.outcome.residual")),
                    "Cleanup attention disappeared from the filter, search or label, or changed media completion")
        let old = try parsed([fastContext, mixedEvent, preservedEvent, fileFailureFinish]).entries[0]
        try require(ProcessingHistoryPanel.render(old).contains(localized("cleanup.not_recorded")),
                    "Primary source cleanup was used to infer output folder removal")
        var wrongOutput = preservedReceipt
        wrongOutput["output_path"] = "/synthetic/other"
        var wrongCleanup = cleanup
        wrongCleanup["output_path"] = "/synthetic/other"
        let inconsistentPaths = try parsed([cleanupContext, try bound("MFB_HISTORY_VERIFICATION", wrongOutput),
            try bound("MFB_HISTORY_OUTPUT_CLEANUP", wrongCleanup), end]).entries[0]
        try require(inconsistentPaths.outputCleanupInvalid && inconsistentPaths.outputCleanups.isEmpty,
                    "Verification and cleanup paths overrode a conflicting recorded output target")
        for (key, value) in [("schema_version", 2 as Any), ("outcome", "guessed"), ("removed_files", -1),
                              ("removed_files", true), ("output_path", "/synthetic/other"), ("run_id", "different-run")] {
            var changed = cleanup
            changed["run_id"] = "synthetic-cleanup-run"
            changed[key] = value
            let bad = try payload("MFB_HISTORY_OUTPUT_CLEANUP", changed)
            let invalid = try parsed([cleanupContext, event, bad, event, end]).entries[0]
            try require(invalid.outputCleanupInvalid && invalid.outputCleanups.isEmpty,
                        "Invalid, conflicting or unbound output cleanup evidence was accepted: \(key)")
        }
        for outcome in ["not_requested", "verification_blocked", "already_absent"] {
            var unmeasured = cleanup
            unmeasured["outcome"] = outcome
            for key in ["removed_files", "already_absent_files", "pruned_directories"] { unmeasured[key] = NSNull() }
            let noAttempt = try bound("MFB_HISTORY_OUTPUT_CLEANUP", unmeasured)
            let operationContext = outcome == "not_requested"
                ? try bound("MFB_HISTORY_CONTEXT", ["schema_version": 1, "inputs": ["/synthetic/input"],
                    "output": "/synthetic/output", "mode": "fast-img", "dry_run": false, "in_place": false, "shortest_path": false])
                : cleanupContext
            let recorded = try parsed([operationContext, noAttempt, end]).entries[0]
            try require(recorded.outputCleanups.first?.removed_files == nil
                        && recorded.outputCleanups.first?.detailText.contains(localized("cleanup.not_measured")) == false
                        && recorded.outputCleanups.first?.detailText.contains("/synthetic/output") == true,
                        "An unattempted cleanup displayed counts or lost its path")
            let contradictory = try parsed([outcome == "not_requested" ? cleanupContext
                : try bound("MFB_HISTORY_CONTEXT", ["schema_version": 1, "inputs": ["/synthetic/input"],
                    "output": "/synthetic/output", "mode": "fast-img", "dry_run": false, "in_place": false, "shortest_path": false]),
                noAttempt, end]).entries[0]
            try require(contradictory.outputCleanupInvalid && contradictory.outputCleanups.isEmpty,
                        "Cleanup outcome contradicted whether folder removal was requested")
        }
        var failedCleanup = cleanup
        failedCleanup["outcome"] = "failed"
        failedCleanup["pruned_directories"] = NSNull()
        failedCleanup["error"] = "synthetic permission denied after two removals"
        let partial = try parsed([cleanupContext, try bound("MFB_HISTORY_OUTPUT_CLEANUP", failedCleanup), end]).entries[0]
        try require(partial.outputCleanups.first?.removed_files == 2
                    && partial.outputCleanups.first?.pruned_directories == nil
                    && partial.outputCleanups.first?.detailText.contains(localized("cleanup.not_measured")) == true
                    && partial.outputCleanups.first?.error == failedCleanup["error"] as? String,
                    "Partial cleanup erased completed work or invented an unmeasured directory count")
    }
    for finish in [completed, failed] {
        let mixed = try parsed([context, mixedEvent, finish]).entries[0]
        try require(!mixed.hasPartialSuccess && mixed.needsAttention
                    && mixed.summary?.img.exit_code == 1 && mixed.summary?.failed_files == ["/synthetic/failed.jpg"]
                    && mixed.statusColor == .systemRed
                    && mixed.succeededLabel == "2" && mixed.finished?.outcome == (finish == completed ? "completed" : "failed"),
                    "Counts without preservation proof became a confirmed partial result")
    }
    let confirmedFileFailures = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "outcome": "failed",
        "completed_with_file_errors": true, "error": "batch completed with 1 failed source(s); failed originals verified and retained"])
    for finish in [completed, fileFailureFinish, confirmedFileFailures] {
        let mixed = try parsed([fastContext, mixedEvent, preservedEvent, finish]).entries[0]
        try require(mixed.hasPartialSuccess && mixed.statusKey == "history.status.partial"
                    && mixed.statusColor == .systemOrange && mixed.succeededLabel == "2",
                    "Verified file failures lost their safe partial result")
    }
    for (key, value) in [("failed_sources_verified", NSNull() as Any), ("failed_sources_verified", 0),
                          ("primary_cleanup_complete", false), ("source_path", "/synthetic/other"),
                          ("output_path", "/synthetic/other"), ("count_status", "UNKNOWN")] {
        var incomplete = preservedReceipt
        incomplete[key] = value
        let entry = try parsed([fastContext, mixedEvent, try payload("MFB_HISTORY_VERIFICATION", incomplete), fileFailureFinish]).entries[0]
        try require(!entry.hasPartialSuccess && entry.succeededLabel == "2",
                    "Missing or unbound preservation evidence became a safe partial result")
    }
    let infrastructureFailure = try parsed([fastContext, mixedEvent, preservedEvent, failed]).entries[0]
    try require(!infrastructureFailure.hasPartialSuccess && infrastructureFailure.statusColor == .systemRed,
                "A later session failure was hidden behind earlier file preservation proof")
    var integritySummary = mixedSummary
    integritySummary["integrity"] = ["state": "WARNINGS", "issue_count": 1]
    let integrityFailure = try parsed([context, try payload("MFB_HISTORY_SUMMARY", integritySummary), failed]).entries[0]
    try require(!integrityFailure.hasPartialSuccess && integrityFailure.statusKey == "result.unconfirmed"
                && integrityFailure.statusColor == .systemRed && integrityFailure.succeededLabel == "2",
                "Preserved successful items hid a known integrity issue in a partial batch")
    for (issueCount, countStatus) in [(0, "MATCH"), (1, "MATCH"), (0, "MISMATCH (1 invariant issue)")] {
        let receipt = HistoryVerification(schema_version: 1, has_warnings: true, issue_count: issueCount,
            source_count: 4, optimized_count: 2, skipped_count: 1, failed_count: 1,
            source_remaining_count: 1, verified_deleted_count: 2, count_status: countStatus,
            source_path: "/synthetic/input", output_path: "/synthetic/output",
            failed_sources_verified: 1, primary_cleanup_complete: true)
        let serious = issueCount > 0 || countStatus.hasPrefix("MISMATCH")
        for perInput in [false, true] {
            var entry = try parsed([fastContext, mixedEvent, preservedEvent, fileFailureFinish]).entries[0]
            if perInput { entry.inputVerifications["/synthetic/input"] = receipt }
            else { entry.verification = receipt }
            try require(entry.hasPartialSuccess != serious && entry.hasVerificationFailure == serious
                        && entry.statusKey == (serious ? "result.unconfirmed" : "history.status.partial")
                        && entry.statusColor == (serious ? .systemRed : .systemOrange)
                        && entry.succeededLabel == "2",
                        "History confused a warning-only partial result with failed verification evidence")
        }
    }
    let cancelledMixed = try parsed([context, mixedEvent, cancelled]).entries[0]
    let unfinishedMixed = try parsed([context, mixedEvent]).entries[0]
    let contradictoryMixed = try parsed([context, mixedEvent, summary, completed]).entries[0]
    try require(cancelledMixed.statusKey == "history.status.cancelled" && !cancelledMixed.hasPartialSuccess
                && unfinishedMixed.statusKey != "history.status.partial" && !unfinishedMixed.hasPartialSuccess
                && contradictoryMixed.statusKey == "history.status.incomplete" && !contradictoryMixed.hasPartialSuccess,
                "Cancelled, unfinished, or contradictory history became an ordinary partial result")
    let unsafeCancelled = try parsed([context, try payload("MFB_HISTORY_SUMMARY", integritySummary), cancelled]).entries[0]
    try require(unsafeCancelled.statusKey == "result.unconfirmed" && unsafeCancelled.statusColor == .systemRed
                && unsafeCancelled.finished?.outcome == "cancelled" && unsafeCancelled.succeededLabel == "2",
                "Cancellation hid a known integrity failure or erased independent processing facts")
    for (issueCount, countStatus) in [(0, "MATCH"), (1, "MATCH"), (0, "MISMATCH (1 invariant issue)")] {
        var receipt = preservedReceipt
        receipt["has_warnings"] = true
        receipt["issue_count"] = issueCount
        receipt["count_status"] = countStatus
        let entry = try parsed([fastContext, mixedEvent,
            try payload("MFB_HISTORY_VERIFICATION", receipt), cancelled]).entries[0]
        let serious = issueCount > 0 || countStatus.hasPrefix("MISMATCH")
        try require(entry.statusKey == (serious ? "result.unconfirmed" : "history.status.cancelled")
                    && (!serious || entry.statusColor == .systemRed)
                    && entry.finished?.outcome == "cancelled" && entry.succeededLabel == "2"
                    && entry.verification?.count_status == countStatus && !entry.hasPartialSuccess,
                    "Cancellation confused an independent verification failure with a warning-only receipt")
    }
    for key in ["succeeded", "skipped", "ignored", "failed", "unprocessed", "exit_code"] {
        var unknownMedia = mixedMedia
        unknownMedia[key] = NSNull()
        var unknownSummary = mixedSummary
        unknownSummary["img"] = unknownMedia
        let unknown = try parsed([context, try payload("MFB_HISTORY_SUMMARY", unknownSummary), failed]).entries[0]
        try require(!unknown.hasPartialSuccess && unknown.statusKey == "history.status.failed",
                    "Unknown \(key) evidence became a reliable partial result")
    }
    var pendingMixedMedia = mixedMedia
    pendingMixedMedia["unprocessed"] = 1
    var pendingMixedSummary = mixedSummary
    pendingMixedSummary["img"] = pendingMixedMedia
    let pendingMixed = try parsed([context, try payload("MFB_HISTORY_SUMMARY", pendingMixedSummary), failed]).entries[0]
    try require(!pendingMixed.hasPartialSuccess && pendingMixed.statusKey == "history.status.failed",
                "Unprocessed sources became a finished partial batch")
    var failedVideo = media
    failedVideo["succeeded"] = 0
    failedVideo["failed"] = 1
    failedVideo["exit_code"] = 1
    var combinedSummary = summaryValue
    combinedSummary["vid"] = failedVideo
    let combined = try parsed([context, try payload("MFB_HISTORY_SUMMARY", combinedSummary), failed]).entries[0]
    try require(!combined.hasPartialSuccess && combined.summary?.img.succeeded == 2 && combined.summary?.vid.failed == 1,
                "Unverified video failures borrowed another pipeline's preservation proof")
    let batches = try parsed([context, summary, completed, context, failed])
    try require(batches.entries.count == 2 && batches.entries[1].summary == nil && batches.entries[1].statusKey == "history.status.failed",
                "History merged independent batches or leaked counts")
    let partialBatches = try parsed([context, summary, completed, context])
    try require(!partialBatches.hasEnd, "An earlier run concealed the unfinished latest run")
    let duplicate = try parsed([context, summary, completed, failed])
    try require(duplicate.entries[0].finished == nil && duplicate.entries[0].needsAttention,
                "Conflicting terminal outcomes were silently overwritten")
    let repeated = try parsed([context, summary, summary, completed, completed])
    try require(repeated.entries[0].statusKey == "history.status.completed", "Repeated identical evidence was treated as conflicting")
    let previewValue: [String: Any] = ["schema_version": 1, "inputs": ["/synthetic/input"],
        "mode": "standard", "dry_run": true, "in_place": false, "shortest_path": false]
    let preview = try parsed([try payload("MFB_HISTORY_CONTEXT", previewValue), completed])
    try require(preview.entries[0].statusKey == "history.status.preview" && !preview.entries[0].needsAttention
                && preview.entries[0].succeededLabel == localized("result.unknown"), "Preview invented media counts or failure")
    var warningPreviewSummary = summaryValue
    warningPreviewSummary["integrity"] = ["state": "WARNINGS", "issue_count": 0]
    let warningPreview = try parsed([try payload("MFB_HISTORY_CONTEXT", previewValue),
        try payload("MFB_HISTORY_SUMMARY", warningPreviewSummary), completed]).entries[0]
    try require(warningPreview.statusKey == "history.status.verification_warnings" && warningPreview.needsAttention,
                "Preview concealed an independent verification warning")
    var nullableMedia = media
    nullableMedia["unprocessed"] = NSNull()
    var nullableSummary = summaryValue
    nullableSummary["img"] = nullableMedia
    let nullable = try parsed([context, try payload("MFB_HISTORY_SUMMARY", nullableSummary), completed])
    try require(nullable.entries[0].statusKey == "history.status.incomplete" && nullable.entries[0].summary?.img.unprocessed == nil,
                "Missing history count became zero or completed")
    for invalidValue: Any in [-1, "4", true, NSNumber(value: UInt64.max)] {
        var invalidMedia = media
        invalidMedia["failed"] = invalidValue
        var invalidSummary = summaryValue
        invalidSummary["img"] = invalidMedia
        let invalid = try parsed([context, try payload("MFB_HISTORY_SUMMARY", invalidSummary), completed])
        try require(invalid.entries[0].summary == nil && invalid.entries[0].statusKey == "history.status.incomplete",
                    "Invalid or overflowing history count was accepted")
    }
    var futureSummary = summaryValue
    futureSummary["schema_version"] = 2
    let future = try parsed([context, try payload("MFB_HISTORY_SUMMARY", futureSummary), completed])
    try require(future.entries[0].summary == nil && !future.entries[0].issues.isEmpty, "Future history schema was silently accepted")
    let invalidReplacement = try parsed([context, summary, try payload("MFB_HISTORY_SUMMARY", futureSummary), summary, completed])
    try require(invalidReplacement.entries[0].summary == nil && invalidReplacement.entries[0].needsAttention,
                "Invalid replacement evidence retained stale counts")
    let verificationValue: [String: Any] = ["schema_version": 1, "has_warnings": false,
        "issue_count": 0, "source_count": 3, "optimized_count": 2, "skipped_count": 1,
        "failed_count": 0, "source_remaining_count": 1, "verified_deleted_count": 2,
        "count_status": "MATCH (1 expected handoff gap)", "source_path": "/synthetic/input", "output_path": "/synthetic/output"]
    let verification = try payload("MFB_HISTORY_VERIFICATION", verificationValue)
    let verified = try parsed([context, verification, summary, completed])
    try require(verified.entries[0].verification?.count_status == "MATCH (1 expected handoff gap)",
                "History reinterpreted the verifier's count status")
    let restoreContext = try payload("MFB_HISTORY_CONTEXT", ["schema_version": 1,
        "inputs": ["/synthetic/input"], "output": "/synthetic/restored_jpeg", "mode": "restore-jpeg",
        "dry_run": false, "in_place": false, "shortest_path": false])
    var restoreReceipt = verificationValue
    restoreReceipt["output_path"] = "/synthetic/restored_jpeg"
    let restored = try parsed([restoreContext, summary, try payload("MFB_HISTORY_VERIFICATION", restoreReceipt), completed]).entries[0]
    let restoredDetails = ProcessingHistoryPanel.render(restored)
    try require(restored.isRestoreJpeg && restored.modeLabel == localized("operation.restore_jpeg")
                && restored.statusKey == "history.status.completed" && restored.succeededLabel == "2"
                && restored.verification?.optimized_count == 2
                && restored.sizeOutcome == localized("history.space.not_applicable_restore")
                && restoredDetails.contains(localized("history.detail.restored_inventory") + ": 2")
                && !restoredDetails.contains(localized("history.detail.optimized_inventory"))
                && !restoredDetails.contains(localized("history.space.title"))
                && !restored.sizeMeasurementsComparable(to: reduced),
                "JPEG restoration used optimization labels, changed counters, or claimed comparable savings")
    let restoreWithoutReceipt = try parsed([restoreContext, summary, completed]).entries[0]
    try require(restoreWithoutReceipt.succeededLabel == "2" && restoreWithoutReceipt.verification == nil
                && !ProcessingHistoryPanel.render(restoreWithoutReceipt).contains("MATCH"),
                "Restoration without a directory receipt invented verified counts")
    let photosRestoreContext = try payload("MFB_HISTORY_CONTEXT", ["schema_version": 1,
        "inputs": ["/synthetic/debug.photoslibrary"], "mode": "restore-jpeg",
        "dry_run": false, "in_place": false, "shortest_path": false])
    let photosRestore = try parsed([photosRestoreContext, summary, completed]).entries[0]
    try require(photosRestore.context?.output == nil && photosRestore.verification == nil
                && photosRestore.issues.isEmpty && photosRestore.statusKey == "history.status.completed"
                && photosRestore.succeededLabel == "2" && !ProcessingHistoryPanel.render(photosRestore).contains("MATCH"),
                "A Photos restore audit without a directory receipt lost its counts or invented verification")
    var wrongRestoreSource = restoreReceipt
    wrongRestoreSource["source_path"] = "/synthetic/other_input"
    var wrongRestoreOutput = restoreReceipt
    wrongRestoreOutput["output_path"] = "/synthetic/other_output"
    var photosDirectoryReceipt = restoreReceipt
    photosDirectoryReceipt["source_path"] = "/synthetic/debug.photoslibrary"
    for (contextMarker, receipt) in [(restoreContext, wrongRestoreSource), (restoreContext, wrongRestoreOutput),
                                     (photosRestoreContext, photosDirectoryReceipt)] {
        let receiptMarker = try payload("MFB_HISTORY_VERIFICATION", receipt)
        let invalid = try parsed([contextMarker, summary, receiptMarker, completed]).entries[0]
        try require(invalid.verification == nil && !invalid.issues.isEmpty
                    && invalid.statusKey == "history.status.incomplete" && invalid.succeededLabel == "2"
                    && invalid.outputPaths == invalid.context?.output
                    && !ProcessingHistoryPanel.render(invalid).contains("MATCH"),
                    "An unrelated restore receipt replaced the bound output, claimed MATCH, or erased processing counts")
        let failedInvalid = try parsed([contextMarker, summary, receiptMarker, failed]).entries[0]
        try require(failedInvalid.verification == nil && failedInvalid.statusKey == "history.status.failed"
                    && failedInvalid.succeededLabel == "2",
                    "Rejecting a restore receipt hid the terminal failure or discarded processing counts")
    }
    var noRestoredMedia = media
    noRestoredMedia["succeeded"] = 0
    noRestoredMedia["skipped"] = 3
    var noRestoredSummary = summaryValue
    noRestoredSummary["img"] = noRestoredMedia
    let noRestored = try parsed([restoreContext, try payload("MFB_HISTORY_SUMMARY", noRestoredSummary), completed]).entries[0]
    try require(noRestored.succeededLabel == "0" && noRestored.summary?.img.skipped == 3
                && noRestored.verification == nil && noRestored.summary?.size == nil,
                "Ineligible JPEG restoration invented outputs or verification evidence")
    let restoreWithSize = try parsed([restoreContext, try payload("MFB_HISTORY_SUMMARY", otherSizeSummary), completed]).entries[0]
    let restoreWithSizeDetails = ProcessingHistoryPanel.render(restoreWithSize)
    try require(restoreWithSize.summary?.size == nil && restoreWithSize.summary?.sizeInvalid == true
                && restoreWithSize.succeededLabel == "2" && restoreWithSize.statusKey == "history.status.incomplete"
                && restoreWithSizeDetails.contains(localized("history.space.invalid"))
                && !restoreWithSizeDetails.contains(localized("history.space.saved", HistoryEntry.sizeLabel(424)))
                && !ProcessingHistoryPanel.renderComparison([restored, restoreWithSize]).contains(localized("history.space.title")),
                "A conversion-size receipt became valid restoration savings or erased real counters")
    let failedRestore = try parsed([restoreContext, summary, failed]).entries[0]
    try require(failedRestore.statusKey == "history.status.failed" && failedRestore.succeededLabel == "2"
                && failedRestore.verification == nil && failedRestore.sizeOutcome == localized("history.space.not_applicable_restore"),
                "Restoration presentation hid a failed batch or fabricated final verification")
    for (issueCount, countStatus) in [(1, "MATCH"), (0, "MISMATCH")] {
        var warningReceipt = restoreReceipt
        warningReceipt["issue_count"] = issueCount
        warningReceipt["count_status"] = countStatus
        let warningEntry = try parsed([restoreContext, summary, try payload("MFB_HISTORY_VERIFICATION", warningReceipt), completed]).entries[0]
        let warningComparison = ProcessingHistoryPanel.renderComparison([warningEntry, warningEntry])
        try require(warningEntry.statusKey == "result.unconfirmed" && warningEntry.statusColor == .systemRed
                    && warningComparison.contains(localized("history.detail.verification_state") + ": WARNINGS")
                    && !warningComparison.contains(localized("history.detail.verification_state") + ": CLEAN"),
                    "History comparison hid a verifier issue or count mismatch behind CLEAN")
    }
    let sources = ["/synthetic/one", "/synthetic/two"]
    let outputs = ["/synthetic/one_optimized", "/synthetic/two_optimized"]
    let multiContext = try payload("MFB_HISTORY_CONTEXT", ["schema_version": 1, "inputs": sources,
        "mode": "standard", "dry_run": false, "in_place": false, "shortest_path": false])
    let planRows: [[String: Any]] = sources.indices.map {
        ["source": sources[$0], "output": outputs[$0], "in_place": false, "requires_verification": true]
    }
    let plan = try payload("MFB_HISTORY_INPUT_PLAN", ["schema_version": 1, "inputs": planRows])
    var firstReceipt = verificationValue
    firstReceipt["source_path"] = sources[0]
    firstReceipt["output_path"] = outputs[0]
    firstReceipt["count_status"] = "MATCH"
    var secondReceipt = firstReceipt
    secondReceipt["source_path"] = sources[1]
    secondReceipt["output_path"] = outputs[1]
    let firstEvent = try payload("MFB_HISTORY_VERIFICATION", firstReceipt)
    let secondEvent = try payload("MFB_HISTORY_VERIFICATION", secondReceipt)
    let multiVerified = try parsed([multiContext, plan, firstEvent, secondEvent, firstEvent, summary, completed]).entries[0]
    try require(multiVerified.issues.isEmpty && multiVerified.inputVerifications.count == 2
                && multiVerified.verification?.source_count == 6 && multiVerified.verification?.optimized_count == 4
                && multiVerified.verification?.count_status == "MATCH" && multiVerified.statusKey == "history.status.completed",
                "Multi-input history lost receipts, double-counted duplicates or rejected independent paths")
    let renderedMulti = ProcessingHistoryPanel.render(multiVerified)
    try require(sources.allSatisfy { renderedMulti.contains($0) } && outputs.allSatisfy { renderedMulti.contains($0) },
                "History hid a planned input or its actual output")
    var explainedReceipt = secondReceipt
    explainedReceipt["count_status"] = "EXPLAINED (1 fewer; all 1 listed below)"
    let multiExplained = try parsed([multiContext, plan, firstEvent,
        try payload("MFB_HISTORY_VERIFICATION", explainedReceipt), summary, completed]).entries[0]
    try require(multiExplained.issues.isEmpty && multiExplained.verification?.count_status == "EXPLAINED",
                "Explained count differences became a MATCH or were rejected")
    let missingReceipt = try parsed([multiContext, plan, firstEvent, summary, completed]).entries[0]
    try require(missingReceipt.verification == nil && missingReceipt.statusKey == "history.status.incomplete",
                "One directory receipt became a whole-batch MATCH")
    var changedReceipt = firstReceipt
    changedReceipt["optimized_count"] = 1
    let conflictingReceipt = try payload("MFB_HISTORY_VERIFICATION", changedReceipt)
    for extra in [conflictingReceipt, verification, "MFB_HISTORY_VERIFICATION={}"] {
        let invalid = try parsed([multiContext, plan, firstEvent, secondEvent, extra, summary, completed]).entries[0]
        try require(invalid.verification == nil && invalid.statusKey == "history.status.incomplete",
                    "Conflicting, unknown or malformed per-input evidence was accepted")
    }
    changedReceipt = firstReceipt
    changedReceipt["output_path"] = outputs[1]
    let wrongOutput = try parsed([multiContext, plan, try payload("MFB_HISTORY_VERIFICATION", changedReceipt), secondEvent, summary, completed]).entries[0]
    try require(wrongOutput.verification == nil && !wrongOutput.issues.isEmpty,
                "A receipt for the wrong planned output was accepted")
    changedReceipt = secondReceipt
    changedReceipt["source_count"] = Int.max
    let overflowing = try parsed([multiContext, plan, firstEvent, try payload("MFB_HISTORY_VERIFICATION", changedReceipt), summary, completed]).entries[0]
    try require(overflowing.verification == nil && overflowing.statusKey == "history.status.incomplete",
                "Overflowing multi-input inventory became MATCH")
    var invalidPlanRows = planRows
    invalidPlanRows[1]["source"] = sources[0]
    let invalidPlan = try payload("MFB_HISTORY_INPUT_PLAN", ["schema_version": 1, "inputs": invalidPlanRows])
    let duplicateInput = try parsed([multiContext, invalidPlan, summary, completed]).entries[0]
    try require(duplicateInput.inputPlan == nil && !duplicateInput.issues.isEmpty,
                "Duplicate or out-of-order input plans were accepted")
    var mixedPlanRows = planRows
    mixedPlanRows[1]["requires_verification"] = false
    let mixedPlan = try payload("MFB_HISTORY_INPUT_PLAN", ["schema_version": 1, "inputs": mixedPlanRows])
    let mixedInputs = try parsed([multiContext, mixedPlan, firstEvent, summary, completed]).entries[0]
    try require(mixedInputs.issues.isEmpty && mixedInputs.verification == nil
                && mixedInputs.inputVerifications.count == 1 && mixedInputs.statusKey == "history.status.completed",
                "Directory inventory was incorrectly attributed to an unmeasured single-file input")
    changedReceipt = firstReceipt
    changedReceipt["has_warnings"] = true
    changedReceipt["issue_count"] = 1
    let mixedWarning = try parsed([multiContext, mixedPlan, try payload("MFB_HISTORY_VERIFICATION", changedReceipt), summary, completed]).entries[0]
    try require(mixedWarning.verification == nil && mixedWarning.hasVerificationWarnings
                && mixedWarning.statusKey == "result.unconfirmed" && mixedWarning.statusColor == .systemRed,
                "A per-input warning disappeared when the batch inventory was unavailable")
    let multiPreview = try payload("MFB_HISTORY_CONTEXT", ["schema_version": 1, "inputs": sources,
        "mode": "standard", "dry_run": true, "in_place": false, "shortest_path": false])
    let previewPlan = try parsed([multiPreview, plan, completed]).entries[0]
    try require(previewPlan.verification == nil && previewPlan.statusKey == "history.status.preview",
                "Preview required processing receipts or fabricated verification")
    try require(reduced.sizeMeasurementsComparable(to: expanded)
                && !reduced.sizeMeasurementsComparable(to: partialSize)
                && !reduced.sizeMeasurementsComparable(to: cancelledMixed),
                "History size comparison accepted missing or cancelled measurements")
    var scopeChanged = reduced
    scopeChanged.summary?.size = HistorySummary.Size(scope: "converted_this_run", input_bytes: 1_024, output_bytes: 512)
    try require(!reduced.sizeMeasurementsComparable(to: scopeChanged), "Different byte measurement scopes became directly comparable")
    var videoOnlySummary = summaryValue
    videoOnlySummary["img"] = inactive
    videoOnlySummary["vid"] = media
    videoOnlySummary["size"] = ["scope": "converted_this_run", "input_bytes": 1_024, "output_bytes": 512]
    let videoOnly = try parsed([context, try payload("MFB_HISTORY_SUMMARY", videoOnlySummary), completed]).entries[0]
    try require(!scopeChanged.sizeMeasurementsComparable(to: videoOnly), "Different active pipelines became comparable size measurements")
    let comparison = ProcessingHistoryPanel.renderComparison([reduced, verified.entries[0]])
    try require(comparison.contains(localized("history.compare.not_comparable"))
                && comparison.contains("MATCH (1 expected handoff gap)")
                && comparison.contains("/synthetic/input") && comparison.contains("/synthetic/output")
                && comparison.contains(HistoryEntry.sizeLabel(1_024))
                && !comparison.contains(localized("history.effective_config")),
                "History comparison lost recorded evidence or invented configuration differences")
    let configuredComparison = ProcessingHistoryPanel.renderComparison([configEntry, combined])
    try require(configuredComparison.contains("img: 0.12.0") && configuredComparison.contains("vid: 0.12.0")
                && configuredComparison.contains("synthetic final failure")
                && !configuredComparison.contains(configEntry.configSnapshots[0].values),
                "History comparison lost worker versions or buried outcomes in configuration JSON")
    func configured(_ marker: [String: Any]) throws -> HistoryEntry {
        try parsed([context, try payload("MFB_HISTORY_CONFIG", marker), summary, completed]).entries[0]
    }
    let oneConfig = try configured(imgConfigValue)
    let repeatedConfig = try parsed([context, imgConfig, imgConfig, summary, completed]).entries[0]
    let sameConfigComparison = ProcessingHistoryPanel.renderComparison([oneConfig, repeatedConfig])
    try require(sameConfigComparison.contains(localized("history.compare.config"))
                && sameConfigComparison.contains(localized("history.compare.config.values.same"))
                && sameConfigComparison.contains(localized("history.compare.config.sources.same"))
                && !sameConfigComparison.contains(localized("history.compare.config.unavailable"))
                && repeatedConfig.configInvocationCount == 2 && repeatedConfig.succeededLabel == "2",
                "Repeated identical snapshots became ambiguous or changed processor counts")
    var changedConfigValue = vidConfigValue
    changedConfigValue["pipeline"] = "img"
    let changedConfig = try configured(changedConfigValue)
    let valuesComparison = ProcessingHistoryPanel.renderComparison([oneConfig, changedConfig])
    try require(valuesComparison.contains(localized("history.compare.config.field", "performance.mode", "\"tight\"", "\"relaxed\""))
                && valuesComparison.contains(localized("history.compare.config.sources.same"))
                && !valuesComparison.contains(oneConfig.configSnapshots[0].values),
                "Recorded value changes were missing or replaced by full JSON")
    changedConfigValue = imgConfigValue
    changedConfigValue["sources"] = ["config_version": "default", "performance.mode": "project:synthetic"]
    let changedSource = try configured(changedConfigValue)
    let sourceComparison = ProcessingHistoryPanel.renderComparison([oneConfig, changedSource])
    try require(sourceComparison.contains(localized("history.compare.config.values.same"))
                && sourceComparison.contains(localized("history.compare.config.field", "performance.mode", "\"CLI\"", "\"project:synthetic\"")),
                "Source-only changes became configuration value changes")
    changedConfigValue["config"] = ["config_version": 1]
    changedConfigValue["sources"] = ["config_version": "default"]
    let missingField = try configured(changedConfigValue)
    for (first, second, oldValue, newValue) in [
        (oneConfig, missingField, "\"tight\"", localized("history.compare.config.missing")),
        (missingField, oneConfig, localized("history.compare.config.missing"), "\"tight\"")
    ] {
        let shown = ProcessingHistoryPanel.renderComparison([first, second])
        try require(shown.contains(localized("history.compare.config.field", "performance.mode", oldValue, newValue)),
                    "Missing configuration fields became defaults or disappeared from the comparison")
    }
    changedConfigValue["config"] = ["config_version": 1, "performance": ["flag": true]]
    changedConfigValue["sources"] = ["config_version": "default", "performance.flag": "CLI"]
    let booleanField = try configured(changedConfigValue)
    changedConfigValue["config"] = ["config_version": 1, "performance": ["flag": 1]]
    let numberField = try configured(changedConfigValue)
    try require(ProcessingHistoryPanel.renderComparison([booleanField, numberField])
                .contains(localized("history.compare.config.field", "performance.flag", "true", "1")),
                "Boolean and numeric configuration values were treated as equal")
    let collidingFields = HistoryConfigSnapshot(pipeline: "img", packageVersion: "0.12.0",
        values: "{\"a.b\":1,\"a\":{\"b\":2}}", sources: "{\"a.b\":\"CLI\"}")
    var rejectedCollidingFields = false
    do {
        _ = try collidingFields.comparisonFields()
    } catch { rejectedCollidingFields = true }
    try require(rejectedCollidingFields, "Configuration field paths silently overwrote each other")
    let ambiguousConfig = try parsed([context, imgConfig, try payload("MFB_HISTORY_CONFIG", [
        "schema_version": 1, "pipeline": "img", "package_version": "0.12.0",
        "config": ["config_version": 1, "performance": ["mode": "relaxed"]],
        "sources": ["config_version": "default", "performance.mode": "CLI"]]), summary, completed]).entries[0]
    var incompleteConfig = oneConfig
    incompleteConfig.issues.append(localized("history.issue.too_large"))
    for unavailable in [success.entries[0], malformedConfig.entries[0], ambiguousConfig, incompleteConfig] {
        let shown = ProcessingHistoryPanel.renderComparison([oneConfig, unavailable])
        try require(shown.contains(localized("history.compare.config.unavailable"))
                    && !shown.contains(localized("history.compare.config.values.same"))
                    && unavailable.succeededLabel == "2",
                    "Missing, invalid, ambiguous or incomplete configuration evidence appeared unchanged")
    }
    try require(ProcessingHistoryPanel.renderComparison([oneConfig, ambiguousConfig])
                .contains(localized("history.compare.config.snapshots", 1, 2)),
                "Ambiguous snapshot counts were hidden or worker invocations were guessed")
    var mismatchValue = verificationValue
    mismatchValue["count_status"] = "MISMATCH (1 invariant issue)"
    let mismatched = try parsed([context, try payload("MFB_HISTORY_VERIFICATION", mismatchValue), summary, completed])
    try require(mismatched.entries[0].needsAttention, "MATCH status ignored a verifier mismatch")
    for rawStatus in ["MISMATCH (0 fewer in optimized)", "MISMATCH (equal file counts, verification requirements unmet)"] {
        var equalCounts = verificationValue
        equalCounts["count_status"] = rawStatus
        let history = try parsed([context, try payload("MFB_HISTORY_VERIFICATION", equalCounts), summary, completed])
        let entry = history.entries[0]
        try require(entry.needsAttention && entry.verification?.count_status == rawStatus
                    && entry.verification?.countStatusForDisplay == localized("history.verification.equal_counts_mismatch"),
                    "An equal-count mismatch lost its warning, original receipt, or localized explanation")
    }
    let conflictVerification = try parsed([context, verification, try payload("MFB_HISTORY_VERIFICATION", mismatchValue), summary, completed])
    try require(conflictVerification.entries[0].verification == nil, "Conflicting verification replaced prior evidence")
    var overflowMedia = media
    overflowMedia["succeeded"] = Int.max
    var overflowSummary = summaryValue
    overflowSummary["img"] = overflowMedia
    let overflow = try parsed([context, try payload("MFB_HISTORY_SUMMARY", overflowSummary), completed])
    try require(overflow.entries[0].summary == nil, "Overflowing history inventory was accepted")
    let legacy = try parsed(["SESSION_STARTED", "SESSION_COMPLETED images_ok=2 images_skip=1 images_fail=0 videos_ok=0 integrity=Some(\"CLEAN\") integrity_issues=0"])
    try require(legacy.entries[0].legacy && legacy.entries[0].statusKey == "history.status.legacy"
                && legacy.entries[0].context == nil && legacy.entries[0].summary?.img.unprocessed == nil,
                "Legacy history invented paths, pending counts or completion")
    var truncated = try records([context, summary, completed])
    truncated.append(Data("{\"ts\":".utf8))
    let damaged = HistoryStore.parse(data: truncated, stamp: "test", audit: fixtureURL)
    try require(!damaged.hasEnd && damaged.entries[0].needsAttention, "Truncated history appeared complete")
    let invalidUTF8 = HistoryStore.parse(data: Data([0xff]), stamp: "test", audit: fixtureURL)
    try require(!invalidUTF8.entries[0].issues.isEmpty, "History silently replaced invalid UTF-8")

    let directory = FileManager.default.temporaryDirectory.resolvingSymlinksInPath()
        .appendingPathComponent("MFBHistorySelfTest-" + UUID().uuidString)
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: directory) }
    let rootAudit = directory.appendingPathComponent("session_audit_test.jsonl")
    try records([context]).write(to: rootAudit)
    let archive = directory.appendingPathComponent("Bundle_test")
    try FileManager.default.createDirectory(at: archive, withIntermediateDirectories: false)
    try records([context, summary, completed]).write(to: archive.appendingPathComponent("session_audit_test.jsonl"))
    try FileManager.default.createSymbolicLink(at: directory.appendingPathComponent("session_audit_link.jsonl"), withDestinationURL: rootAudit)
    let scanned = try HistoryStore.load(directory: directory)
    try require(scanned.entries.count == 1, "History duplicate or symlink filtering returned \(scanned.entries.count) records")
    try require(scanned.entries[0].audit.deletingLastPathComponent().resolvingSymlinksInPath().path == archive.resolvingSymlinksInPath().path,
                "History archive selection mismatch: \(scanned.entries[0].audit.path) expected \(archive.path)")
    try require(scanned.entries[0].statusKey == "history.status.completed",
                "History archive status was \(scanned.entries[0].statusKey): \(scanned.entries[0].issues)")
    let projectLog = archive.appendingPathComponent("MFB_synthetic_test.log")
    try Data("synthetic log".utf8).write(to: projectLog)
    try Data("synthetic verbose".utf8).write(to: archive.appendingPathComponent("verbose_test.log"))
    let withLogs = try HistoryStore.load(directory: directory)
    try require(withLogs.entries[0].logs.first?.resolvingSymlinksInPath().path == projectLog.resolvingSymlinksInPath().path,
                "Verbose log concealed the main session log")
    try records([context, completed]).write(to: archive.appendingPathComponent("session_audit_test.jsonl"))
    try records([context, summary, completed]).write(to: rootAudit)
    let richerActive = try HistoryStore.load(directory: directory)
    try require(richerActive.entries[0].summary != nil, "A sparse archived copy concealed richer result evidence")
    try records([context, summary, completed]).write(to: archive.appendingPathComponent("session_audit_test.jsonl"))
    try records([context, summary, completed, context]).write(to: rootAudit)
    let newerActive = try HistoryStore.load(directory: directory)
    try require(newerActive.entries.count == 2 && newerActive.entries[0].statusKey == "history.status.incomplete",
                "A completed archive concealed a newer unfinished active batch")
    try records([context, summary, completed, context]).write(to: archive.appendingPathComponent("session_audit_test.jsonl"))
    try records([context, summary, completed]).write(to: rootAudit)
    let newerArchive = try HistoryStore.load(directory: directory)
    try require(newerArchive.entries.count == 2 && newerArchive.entries[0].statusKey == "history.status.incomplete",
                "A completed active copy concealed a newer unfinished archived batch")
    try records([context, summary, completed]).write(to: archive.appendingPathComponent("session_audit_test.jsonl"))
    try records([context, summary, failed]).write(to: rootAudit)
    let conflict = try HistoryStore.load(directory: directory)
    try require(conflict.entries[0].summary == nil && conflict.entries[0].finished == nil
                && conflict.entries[0].needsAttention, "Conflicting archive copies concealed a terminal failure")

    let namedRoot = directory.appendingPathComponent("named-archive-case")
    let namedArchive = namedRoot.appendingPathComponent("Photos_Bundle_named")
    try FileManager.default.createDirectory(at: namedArchive, withIntermediateDirectories: true)
    try records([context, summary, completed]).write(to: namedArchive.appendingPathComponent("session_audit_named.jsonl"))
    let named = try HistoryStore.load(directory: namedRoot)
    try require(named.entries.count == 1
                && named.entries[0].audit.deletingLastPathComponent().resolvingSymlinksInPath().path
                    == namedArchive.resolvingSymlinksInPath().path,
                "Named archive was not discovered: \(named.entries.map { $0.audit.path })")

    let databaseURL = directory.appendingPathComponent("history.sqlite3")
    func writeDatabase(_ sessions: [(String, [String])], schema: Int = 1, destination: URL? = nil) throws {
        var database: OpaquePointer?
        guard sqlite3_open_v2((destination ?? databaseURL).path, &database, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil) == SQLITE_OK,
              let database else { throw HostError(message: "Unable to create synthetic history database") }
        defer { sqlite3_close(database) }
        let setup = """
        DROP TABLE IF EXISTS history_removed_sessions_v1;
        DROP TABLE IF EXISTS history_output;
        DROP TABLE IF EXISTS history_events;
        DROP TABLE IF EXISTS history_sessions;
        CREATE TABLE history_sessions(session_id TEXT PRIMARY KEY, updated_at TEXT NOT NULL);
        CREATE TABLE history_events(sequence INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL REFERENCES history_sessions(session_id), ts TEXT NOT NULL, event TEXT NOT NULL);
        CREATE INDEX history_events_session_sequence ON history_events(session_id, sequence);
        CREATE INDEX history_sessions_updated_at ON history_sessions(updated_at);
        \((2...3).contains(schema) ? "CREATE TABLE history_output(sequence INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL REFERENCES history_sessions(session_id), ts TEXT NOT NULL, pipeline TEXT NOT NULL, line TEXT NOT NULL); CREATE INDEX history_output_session_sequence ON history_output(session_id, sequence);" : "")
        PRAGMA user_version = \(schema);
        BEGIN;
        """
        guard sqlite3_exec(database, setup, nil, nil, nil) == SQLITE_OK else {
            throw HostError(message: "Synthetic history schema failed")
        }
        var insertSession: OpaquePointer?
        var insertEvent: OpaquePointer?
        defer { sqlite3_finalize(insertSession); sqlite3_finalize(insertEvent) }
        guard sqlite3_prepare_v2(database, "INSERT INTO history_sessions VALUES (?, ?)", -1, &insertSession, nil) == SQLITE_OK,
              sqlite3_prepare_v2(database, "INSERT INTO history_events(session_id, ts, event) VALUES (?, ?, ?)", -1, &insertEvent, nil) == SQLITE_OK
        else { throw HostError(message: "Synthetic history insert prepare failed") }
        func insert(_ query: OpaquePointer?, _ values: [String]) throws {
            sqlite3_reset(query)
            for (index, value) in values.enumerated() {
                guard value.withCString({ sqlite3_bind_text(query, Int32(index + 1), $0, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self)) }) == SQLITE_OK
                else { throw HostError(message: "Synthetic history binding failed") }
            }
            guard sqlite3_step(query) == SQLITE_DONE else { throw HostError(message: "Synthetic history insert failed") }
        }
        for (stamp, events) in sessions {
            let timestamp = "2026-10-07T01:02:03.123456Z"
            try insert(insertSession, [stamp, timestamp])
            for event in events { try insert(insertEvent, [stamp, timestamp, event]) }
        }
        guard sqlite3_exec(database, "COMMIT", nil, nil, nil) == SQLITE_OK else {
            throw HostError(message: "Synthetic history commit failed")
        }
    }
    do {
    let coldDirectory = directory.appendingPathComponent("cold-history")
    try FileManager.default.createDirectory(at: coldDirectory, withIntermediateDirectories: false)
    let coldDatabase = coldDirectory.appendingPathComponent("history.sqlite3")
    try writeDatabase([("cold", [context, summary, completed])], schema: 2, destination: coldDatabase)
    func nativeReadAccess(_ persist: Int32, createWAL: Bool) throws {
        var connection: OpaquePointer?
        guard sqlite3_open_v2(try HistoryStore.databasePath(coldDatabase), &connection, SQLITE_OPEN_READWRITE | SQLITE_OPEN_NOFOLLOW, nil) == SQLITE_OK,
              let connection else { throw HostError(message: "Open cold native fixture failed") }
        defer { sqlite3_close(connection) }
        var value = persist
        try require(sqlite3_file_control(connection, "main", SQLITE_FCNTL_PERSIST_WAL, &value) == SQLITE_OK,
                    "Set fixture WAL persistence failed")
        try require(sqlite3_exec(connection, createWAL ? "PRAGMA journal_mode=WAL" : "PRAGMA query_only=ON; PRAGMA user_version", nil, nil, nil) == SQLITE_OK,
                    "Read cold native fixture failed")
    }
    try nativeReadAccess(0, createWAL: true)
    let coldBytes = try Data(contentsOf: coldDatabase)
    try require(try HistoryStore.needsReadOnlyPreparation(directory: coldDirectory),
                "Cold WAL history must request preparation rather than appear empty")
    var preparations = 0
    let coldLoaded = try HistoryStore.loadForDisplay(directory: coldDirectory) {
        preparations += 1
        try nativeReadAccess(1, createWAL: false)
    }
    try require(preparations == 1 && coldLoaded.entries.count == 1
                && coldLoaded.entries.first?.succeededLabel == "2"
                && (try Data(contentsOf: coldDatabase)) == coldBytes,
                "Cold history preparation lost or rewrote records")
    _ = try HistoryStore.loadForDisplay(directory: coldDirectory) {
        throw HostError(message: "Readable history must not be reopened writable")
    }
    }
    var pendingMedia = media
    pendingMedia["unprocessed"] = 1
    var pendingSummary = summaryValue
    pendingSummary["img"] = pendingMedia
    var fileFailureMedia = media
    fileFailureMedia["failed"] = 1
    var fileFailureSummary = summaryValue
    fileFailureSummary["img"] = fileFailureMedia
    try writeDatabase([
        ("test", [context, verification, summary, completed]),
        ("failed", [context, summary, failed]),
        ("cancelled", [context, summary, cancelled]),
        ("preview", [try payload("MFB_HISTORY_CONTEXT", previewValue), completed]),
        ("pending", [context, try payload("MFB_HISTORY_SUMMARY", pendingSummary), completed]),
        ("file_failures", [context, try payload("MFB_HISTORY_SUMMARY", fileFailureSummary), completed]),
        ("warnings", [context, try payload("MFB_HISTORY_VERIFICATION", mismatchValue), summary, completed]),
        ("invalid", [context, try payload("MFB_HISTORY_SUMMARY", futureSummary), completed]),
        ("empty", [])
    ])
    let databaseBytes = try Data(contentsOf: databaseURL)
    try require(try !HistoryStore.needsReadOnlyPreparation(directory: directory),
                "A readable database must not request writable preparation")
    let readReceipt: [String: Any] = ["schema_version": 1, "kind": "history_readonly_access",
        "source": try HistoryStore.databasePath(databaseURL), "history_schema_version": 1]
    try HistoryReadOnlyAccessReceipt.validate(JSONSerialization.data(withJSONObject: readReceipt), directory: directory)
    for override in [["source": databaseURL.path + ".other"], ["history_schema_version": 99]] as [[String: Any]] {
        var invalid = readReceipt
        invalid.merge(override) { _, new in new }
        do {
            try HistoryReadOnlyAccessReceipt.validate(JSONSerialization.data(withJSONObject: invalid), directory: directory)
            throw HostError(message: "Unrelated or unsupported history preparation was accepted")
        } catch let error as HostError {
            try require(error.message != "Unrelated or unsupported history preparation was accepted",
                        "Unrelated or unsupported history preparation was accepted")
        }
    }
    try FileManager.default.setAttributes([.posixPermissions: 0o444], ofItemAtPath: databaseURL.path)
    let databaseLoaded = try HistoryStore.load(directory: directory)
    let expectedStatuses = ["history.status.completed", "history.status.failed", "history.status.cancelled",
        "history.status.preview", "history.status.unfinished", "history.status.file_failures",
        "result.unconfirmed", "history.status.incomplete", "history.status.incomplete"]
    try require(databaseLoaded.entries.map(\.statusKey).sorted() == expectedStatuses.sorted(),
                "Database history changed counted terminal states")
    try require(databaseLoaded.entries.filter { $0.stamp == "test" }.count == 1
                && databaseLoaded.entries.first(where: { $0.stamp == "test" })?.succeededLabel == "2"
                && databaseLoaded.entries.first(where: { $0.stamp == "test" })?.logs.first?.resolvingSymlinksInPath().path == projectLog.resolvingSymlinksInPath().path,
                "Legacy copies overrode database evidence or lost associated logs")
    try MainActor.assumeIsolated {
        _ = NSApplication.shared
        try ProcessingHistoryPanel(directory: directory).validateDatabaseLoadForSelfTest(expectedStatuses: expectedStatuses)
    }
    try require(try Data(contentsOf: databaseURL) == databaseBytes
                && !FileManager.default.fileExists(atPath: databaseURL.path + "-wal")
                && !FileManager.default.fileExists(atPath: databaseURL.path + "-shm")
                && !FileManager.default.fileExists(atPath: databaseURL.path + "-journal"),
                "History read mutated the database or created sidecars")
    try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: databaseURL.path)
    try records(["SESSION_STARTED", "SESSION_COMPLETED images_ok=1"]).write(to: directory.appendingPathComponent("session_audit_legacy.jsonl"))
    let mixed = try HistoryStore.load(directory: directory)
    try require(mixed.entries.count == expectedStatuses.count + 1 && mixed.entries.contains { $0.stamp == "legacy" && $0.legacy },
                "Database migration concealed unrelated legacy sessions")
    let retainedAuditBytes = try Data(contentsOf: rootAudit)
    do {
        var removedDB: OpaquePointer?
        guard sqlite3_open_v2(databaseURL.path, &removedDB, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let removedDB else {
            throw HostError(message: "Synthetic removal registry open failed")
        }
        defer { sqlite3_close(removedDB) }
        guard sqlite3_exec(removedDB, """
            CREATE TABLE history_removed_sessions_v1(session_id TEXT PRIMARY KEY NOT NULL);
            INSERT INTO history_removed_sessions_v1 VALUES ('test');
            DELETE FROM history_events WHERE session_id='test';
            DELETE FROM history_sessions WHERE session_id='test';
            """, nil, nil, nil) == SQLITE_OK else { throw HostError(message: "Synthetic removal registry setup failed") }
    }
    let removedHistory = try HistoryStore.load(directory: directory)
    try require(!removedHistory.entries.contains { $0.stamp == "test" }
        && removedHistory.entries.contains { $0.stamp == "legacy" }
        && (try Data(contentsOf: rootAudit)) == retainedAuditBytes,
        "Retained legacy audit resurrected a removed database session or was altered")
    let many = (0...HistoryStore.maximumSessions).map { (String(format: "session_%03d", $0), [context, summary, completed]) }
    try writeDatabase(many)
    try records([context, summary, failed]).write(to: directory.appendingPathComponent("session_audit_session_000.jsonl"))
    let bounded = try HistoryStore.load(directory: directory)
    try require(bounded.limited && bounded.entries.count == HistoryStore.maximumSessions
                && !bounded.entries.contains { $0.stamp == "session_000" },
                "Database session bound leaked an older database-owned JSONL copy")
    try writeDatabase([("record_limit", Array(repeating: "MFB_HISTORY_FUTURE=", count: HistoryStore.maximumRecordsPerSession + 1))])
    let recordLimit = try HistoryStore.load(directory: directory)
    try require(recordLimit.limited && recordLimit.entries.first(where: { $0.stamp == "record_limit" })?.needsAttention == true,
                "Database record bound appeared complete")
    try writeDatabase([("entry_limit", Array(repeating: context, count: HistoryStore.maximumEntriesPerSession + 1))])
    let entryLimit = try HistoryStore.load(directory: directory)
    try require(entryLimit.entries.filter { $0.stamp == "entry_limit" }.count == HistoryStore.maximumEntriesPerSession
                && entryLimit.entries.first(where: { $0.stamp == "entry_limit" })?.needsAttention == true,
                "Database entries bypassed the shared parser bound")
    let largeEvent = "MFB_HISTORY_FUTURE=" + String(repeating: "x", count: HistoryStore.maximumAuditBytes / 2)
    try writeDatabase([("byte_limit", [largeEvent, largeEvent])])
    let byteLimit = try HistoryStore.load(directory: directory)
    try require(byteLimit.limited && byteLimit.entries.first(where: { $0.stamp == "byte_limit" })?.needsAttention == true,
                "Database byte bound appeared complete")
    let oversizedEvent = "MFB_HISTORY_FUTURE=" + String(repeating: "x", count: HistoryStore.maximumAuditBytes + 1)
    try writeDatabase([("oversized", [oversizedEvent]), ("test", [context, summary, completed])])
    let oversized = try HistoryStore.load(directory: directory)
    try require(oversized.limited && oversized.entries.first(where: { $0.stamp == "oversized" })?.needsAttention == true
                && oversized.entries.first(where: { $0.stamp == "test" })?.statusKey == "history.status.completed",
                "One oversized database session concealed other valid sessions")
    func requireReadFailure(_ message: String) throws {
        do { _ = try HistoryStore.load(directory: directory) }
        catch { return }
        throw HostError(message: message)
    }
    var outputContext: [String: Any] = ["schema_version": 1, "inputs": ["/synthetic/input"], "mode": "fast-img",
        "dry_run": false, "in_place": false, "shortest_path": false, "version": "0.12.0", "retry": true,
        "resume": false, "no_resume": false, "output_sequence": 0]
    do {
        let dir = directory.appendingPathComponent("terminal-export")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
        let context = try payload("MFB_HISTORY_CONTEXT", outputContext.merging(["run_id": "terminal-test",
            "output": "/synthetic/output", "shortest_path": true]) { _, new in new })
        let cleanup = try payload("MFB_HISTORY_OUTPUT_CLEANUP", ["schema_version": 1, "run_id": "terminal-test",
            "output_path": "/synthetic/output", "outcome": "verification_blocked", "error": NSNull()])
        let cases: [(String, [String: Any])] = [("file-errors", ["completed_with_file_errors": true]),
            ("quarantine", ["photos_quarantine_blocked": 4]), ("unavailable", ["verification_unavailable": "checkpoint"]),
            ("older", [:])]
        try writeDatabase(try cases.map { stamp, fields in
            let terminal: [String: Any] = ["schema_version": 1, "run_id": "terminal-test", "outcome": "failed",
                "output_sequence": 0, "error": "synthetic terminal failure"]
            return (stamp, [context, cleanup, try payload("MFB_HISTORY_FINISHED", terminal.merging(fields) { _, new in new })])
        }, schema: 3, destination: dir.appendingPathComponent("history.sqlite3"))
        let loaded = try HistoryStore.load(directory: dir)
        try require(loaded.entries.count == cases.count, "Missing cold terminal export fixtures")
        for entry in loaded.entries {
            let document = try JSONSerialization.jsonObject(with: HistoryStore.diagnosticArtifact(for: entry)) as? [String: Any]
            let finished = document?["finished"] as? [String: Any]
            let storedCleanup = document?["output_cleanup"] as? [String: Any]
            try require(document?["display_status_key"] as? String == entry.statusKey
                && storedCleanup?["state"] as? String == "recorded"
                && (entry.stamp == "file-errors" ? finished?["completed_with_file_errors"] as? Bool == true : finished?["completed_with_file_errors"] is NSNull)
                && (entry.stamp == "quarantine" ? finished?["photos_quarantine_blocked"] as? Int == 4 : finished?["photos_quarantine_blocked"] is NSNull)
                && (entry.stamp == "unavailable" ? finished?["verification_unavailable"] as? String == "checkpoint"
                    && entry.statusKey == "result.independent_verification.title" : finished?["verification_unavailable"] is NSNull),
                "Cold history and diagnostic export disagreed on terminal evidence for \(entry.stamp)")
        }
    }
    let firstContext = try payload("MFB_HISTORY_CONTEXT", outputContext)
    outputContext["output_sequence"] = 1
    let secondContext = try payload("MFB_HISTORY_CONTEXT", outputContext)
    let firstFinished = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "outcome": "failed", "output_sequence": 1, "error": "synthetic failure"])
    let secondFinished = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "outcome": "completed", "output_sequence": HistoryStore.maximumOutputLines + 3])
    try writeDatabase([("output", [firstContext, firstFinished, secondContext, summary, secondFinished])], schema: 2)
    var outputDB: OpaquePointer?
    guard sqlite3_open_v2(databaseURL.path, &outputDB, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let outputDB else {
        throw HostError(message: "Synthetic output database open failed")
    }
    let outputSQL = """
    INSERT INTO history_output(session_id, ts, pipeline, line) VALUES ('output', '2026-10-07T01:02:03Z', 'IMG', 'synthetic first failure');
    WITH RECURSIVE rows(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM rows WHERE n<=\(HistoryStore.maximumOutputLines + 1))
    INSERT INTO history_output(session_id, ts, pipeline, line) SELECT 'output', '2026-10-07T01:02:04Z', 'IMG', 'synthetic next run ' || n FROM rows;
    UPDATE history_output SET line='\(processingPhase)' WHERE sequence=2;
    UPDATE history_output SET line='[WARN] /synthetic/item.jpg: warning 42' WHERE sequence BETWEEN 3 AND 1001;
    UPDATE history_output SET line='ERR: \u{001B}[33m[WARN] /synthetic/item.jpg: warning 42\u{001B}[0m' WHERE sequence=999;
    UPDATE history_output SET line='\(verificationPhase)' WHERE sequence=1000;
    UPDATE history_output SET pipeline='VID', line='[FAIL] /synthetic/item.jpg: warning 42' WHERE sequence=1002;
    """
    let inserted = sqlite3_exec(outputDB, outputSQL, nil, nil, nil)
    sqlite3_close(outputDB)
    try require(inserted == SQLITE_OK, "Synthetic output insert failed")
    let outputBytes = try Data(contentsOf: databaseURL)
    let outputEntries = try HistoryStore.load(directory: directory).entries.filter { $0.stamp == "output" }
        .sorted { ($0.context?.output_sequence ?? -1) < ($1.context?.output_sequence ?? -1) }
    try require(outputEntries.count == 2, "Output sessions merged watch-mode batches")
    let firstOutput = try HistoryStore.output(for: outputEntries[0])
    try require(firstOutput.total == 1 && firstOutput.shown == 1 && firstOutput.text.contains("first failure")
                && !firstOutput.text.contains("next run") && firstOutput.rows[0].pipeline == "IMG"
                && firstOutput.rows[0].line == "synthetic first failure", "Output leaked another batch or lost diagnostic identity")
    let nextOutput = try HistoryStore.output(for: outputEntries[1])
    try require(nextOutput.total == Int64(HistoryStore.maximumOutputLines + 2)
                && nextOutput.shown == HistoryStore.maximumOutputLines
                && !nextOutput.text.contains("first failure") && nextOutput.text.hasSuffix("synthetic next run 1002"),
                "Bounded output lost latest records or invented a count")
    let olderOutput = try HistoryStore.output(for: outputEntries[1], cursor: nextOutput.rows.first!.sequence,
                                            direction: .older, upperSnapshot: nextOutput.upper)
    try require(olderOutput.shown == 2 && !olderOutput.hasOlder && olderOutput.hasNewer
                && olderOutput.firstOrdinal == 1 && nextOutput.firstOrdinal == 3
                && olderOutput.rows.last!.sequence + 1 == nextOutput.rows.first!.sequence,
                "Keyset navigation overlapped, skipped, or miscounted output rows")
    let newerOutput = try HistoryStore.output(for: outputEntries[1], cursor: olderOutput.rows.last!.sequence,
                                            direction: .newer, upperSnapshot: olderOutput.upper)
    try require(newerOutput.rows.map(\.sequence) == nextOutput.rows.map(\.sequence)
                && !newerOutput.hasNewer && newerOutput.total == nextOutput.total,
                "Newer navigation did not reproduce the bounded snapshot")
    let interrupted = HistoryStore.parse(data: try records([firstContext, secondContext, secondFinished]), stamp: "output", audit: databaseURL)
    try require(try HistoryStore.output(for: interrupted.entries[0]).total == 1,
                "An incomplete earlier batch leaked later output")
    let missingBoundary = try parsed([firstContext, completed])
    try require(missingBoundary.entries[0].finished == nil && missingBoundary.entries[0].needsAttention,
                "Missing terminal output boundary appeared complete")
    try require(try Data(contentsOf: databaseURL) == outputBytes, "Output view mutated the history database")
    try MainActor.assumeIsolated { try ProcessingHistoryPanel(directory: directory).validateOutputForSelfTest() }
    try require(try Data(contentsOf: databaseURL) == outputBytes, "Output action mutated the history database")
    let batchIssues = try HistoryStore.batchIssues(for: outputEntries[1])
    try require(batchIssues.scannedRows == 1_002 && batchIssues.occurrences == 999 && batchIssues.groups.count == 3
                && batchIssues.start == 1 && batchIssues.upper == 1_003 && batchIssues.endSource == "terminal_boundary"
                && batchIssues.groups[0].count == 997 && batchIssues.groups[0].phase == "processing"
                && batchIssues.groups[0].firstSequence == 3 && batchIssues.groups[0].lastSequence == 999
                && batchIssues.groups[0].firstOriginal.contains("[WARN] /synthetic/item.jpg: warning 42")
                && batchIssues.groups[0].lastOriginal.contains("ERR: \u{001B}[33m")
                && batchIssues.groups[1].count == 1 && batchIssues.groups[1].phase == "verification"
                && batchIssues.groups[2].pipeline == "VID" && batchIssues.groups[2].phase == nil
                && batchIssues.groups[2].severity == "failure",
                "Whole batch issues lost earlier-page phases, original rows, exact occurrences, or pipeline/severity boundaries")
    let firstBatchIssues = try HistoryStore.batchIssues(for: outputEntries[0])
    try require(firstBatchIssues.scannedRows == 1 && firstBatchIssues.groups.isEmpty && firstBatchIssues.occurrences == 0,
                "Whole batch issues leaked another batch or guessed failure from ordinary output")
    let cancelledScan = HistoryStore.IssueScanControl()
    cancelledScan.cancel()
    do {
        _ = try HistoryStore.batchIssues(for: outputEntries[1], control: cancelledScan)
        throw HostError(message: "Cancelled issue scan returned counts")
    } catch {
        try require(error.localizedDescription == localized("history.batch_issues.cancelled"), "Issue cancellation hid its explicit reason")
    }
    try require(try Data(contentsOf: databaseURL) == outputBytes, "Whole batch issues mutated the history database")
    var fixtureDB: OpaquePointer?
    guard sqlite3_open_v2(databaseURL.path, &fixtureDB, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let fixtureDB else {
        throw HostError(message: "Synthetic byte-budget fixture open failed")
    }
    let byteSQL = """
    UPDATE history_output SET line=CAST(zeroblob(\(HistoryStore.maximumOutputBytes / 2)) AS TEXT) WHERE sequence IN (1001,1002);
    UPDATE history_output SET line=CAST(zeroblob(\(HistoryStore.maximumOutputBytes + 1)) AS TEXT) WHERE sequence=1003;
    UPDATE history_output SET line=x'ff' WHERE sequence=1000;
    """
    let byteResult = sqlite3_exec(fixtureDB, byteSQL, nil, nil, nil)
    sqlite3_close(fixtureDB)
    try require(byteResult == SQLITE_OK, "Synthetic byte-budget fixture insert failed")
    do {
        _ = try HistoryStore.batchIssues(for: outputEntries[1])
        throw HostError(message: "Invalid or oversized whole-batch output returned partial counts")
    } catch {
        try require(error.localizedDescription != "Invalid or oversized whole-batch output returned partial counts",
                    "Invalid whole-batch output appeared complete")
    }
    let byteSnapshot = try Data(contentsOf: databaseURL)
    let bytePage = try HistoryStore.output(for: outputEntries[1])
    try require(bytePage.text.utf8.count <= HistoryStore.maximumOutputBytes && !bytePage.issues.isEmpty
                && bytePage.rows.last?.sequence == 1003 && bytePage.hasOlder,
                "Oversized first row did not produce an explicit, bounded, navigable issue")
    let byteOlder = try HistoryStore.output(for: outputEntries[1], cursor: bytePage.rows.first!.sequence,
                                          direction: .older, upperSnapshot: bytePage.upper)
    try require(!byteOlder.rows.isEmpty && byteOlder.rows.last!.sequence < bytePage.rows.first!.sequence
                && byteOlder.text.utf8.count <= HistoryStore.maximumOutputBytes && !byteOlder.issues.isEmpty,
                "Byte-limited output navigation did not make forward progress")
    try require(try Data(contentsOf: databaseURL) == byteSnapshot, "Byte-budget navigation mutated the database")
    var ongoing = outputEntries[1]
    ongoing.finished = nil
    ongoing.outputUpperSequence = nil
    let ongoingPage = try HistoryStore.output(for: ongoing)
    var appendDB: OpaquePointer?
    guard sqlite3_open_v2(databaseURL.path, &appendDB, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let appendDB else {
        throw HostError(message: "Synthetic snapshot fixture open failed")
    }
    let appended = sqlite3_exec(appendDB, "INSERT INTO history_output(session_id, ts, pipeline, line) VALUES ('output', 'synthetic', 'IMG', 'appended after snapshot')", nil, nil, nil)
    sqlite3_close(appendDB)
    try require(appended == SQLITE_OK, "Synthetic snapshot append failed")
    let frozenPage = try HistoryStore.output(for: ongoing, upperSnapshot: ongoingPage.upper)
    let refreshedPage = try HistoryStore.output(for: ongoing)
    try require(frozenPage.total == ongoingPage.total && frozenPage.upper == ongoingPage.upper
                && frozenPage.rows.map(\.sequence) == ongoingPage.rows.map(\.sequence)
                && !frozenPage.text.contains("appended after snapshot")
                && refreshedPage.total == ongoingPage.total + 1 && refreshedPage.text.contains("appended after snapshot"),
                "Ongoing output snapshot shifted after an append")
    var emptyOutput = outputEntries[0]
    emptyOutput.finished = nil
    emptyOutput.outputUpperSequence = 0
    let emptyPage = try HistoryStore.output(for: emptyOutput)
    try require(emptyPage.rows.isEmpty && emptyPage.total == 0 && emptyPage.firstOrdinal == 0
                && !emptyPage.hasOlder && !emptyPage.hasNewer && emptyPage.issues.isEmpty,
                "Empty output invented a range, issue, or navigation")
    func refuseExport(_ operation: () throws -> Void, _ message: String) throws {
        do { try operation() } catch { return }
        throw HostError(message: message)
    }
    try writeDatabase([("issue_limit", [firstContext])], schema: 2)
    var limitDB: OpaquePointer?
    guard sqlite3_open_v2(databaseURL.path, &limitDB, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let limitDB else {
        throw HostError(message: "Synthetic issue limit database open failed")
    }
    let issueLimitSQL = """
    WITH RECURSIVE rows(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM rows WHERE n<4097)
    INSERT INTO history_output(session_id, ts, pipeline, line)
    SELECT 'issue_limit', 'synthetic', 'IMG', '[WARN] /synthetic/item.jpg: exact value ' || n FROM rows;
    """
    guard sqlite3_exec(limitDB, issueLimitSQL, nil, nil, nil) == SQLITE_OK else {
        sqlite3_close(limitDB)
        throw HostError(message: "Synthetic issue limit fixture insert failed")
    }
    let limitEntry = try HistoryStore.load(directory: directory).entries.first { $0.stamp == "issue_limit" }!
    try refuseExport({ _ = try HistoryStore.batchIssues(for: limitEntry) }, "Excessive issue groups returned partial counts")
    guard sqlite3_exec(limitDB, "UPDATE history_output SET line='synthetic ordinary line'; WITH RECURSIVE rows(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM rows WHERE n<\(HistoryStore.maximumRecordsPerSession - 4096)) INSERT INTO history_output(session_id, ts, pipeline, line) SELECT 'issue_limit', 'synthetic', 'IMG', 'synthetic ordinary line' FROM rows", nil, nil, nil) == SQLITE_OK else {
        sqlite3_close(limitDB)
        throw HostError(message: "Synthetic issue row limit fixture insert failed")
    }
    sqlite3_close(limitDB)
    let limitBytes = try Data(contentsOf: databaseURL)
    try refuseExport({ _ = try HistoryStore.batchIssues(for: limitEntry) }, "Excessive ordinary rows appeared as zero complete issues")
    try require(try Data(contentsOf: databaseURL) == limitBytes, "Refused issue scans mutated their source")
    let exportConfig = try payload("MFB_HISTORY_CONFIG", ["schema_version": 1, "pipeline": "img", "package_version": "0.12.0", "invocation_id": "synthetic-call-1",
        "config": ["config_version": 1, "execution": ["error_mode": "log-and-continue"]],
        "sources": ["config_version": "default", "execution.error_mode": "CLI"]])
    var exportContextValue = outputContext
    exportContextValue["output_sequence"] = 2
    let exportContext = try payload("MFB_HISTORY_CONTEXT", exportContextValue)
    exportContextValue["output_sequence"] = 6
    let adjacentContext = try payload("MFB_HISTORY_CONTEXT", exportContextValue)
    var unknownSummaryValue = summaryValue
    unknownSummaryValue["img"] = ["active": true, "succeeded": NSNull(), "skipped": NSNull(), "failed": NSNull(),
        "ignored": NSNull(), "unprocessed": NSNull(), "exit_code": NSNull()]
    let unknownSummary = try payload("MFB_HISTORY_SUMMARY", unknownSummaryValue)
    let exportFinished = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "outcome": "failed",
        "error": "synthetic terminal failure", "output_sequence": 6])
    try writeDatabase([("export", [exportContext, launch, spawn, exportConfig, exited, storage, unknownSummary, exportFinished, adjacentContext, secondLaunch])], schema: 3)
    var exportDB: OpaquePointer?
    guard sqlite3_open_v2(databaseURL.path, &exportDB, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let exportDB else {
        throw HostError(message: "Synthetic export database open failed")
    }
    let warningLine = "ERR: \u{001B}[33m[WARN] /synthetic/one.jpg: exact warning 1\u{001B}[0m"
    let errorLine = "[FAIL] /synthetic/two.jpg: exact error 2"
    var outputInsert: OpaquePointer?
    guard sqlite3_prepare_v2(exportDB, "INSERT INTO history_output(session_id, ts, pipeline, line) VALUES ('export', 'synthetic timestamp', 'IMG', ?)", -1,
                            &outputInsert, nil) == SQLITE_OK, let insertOutput = outputInsert else {
        throw HostError(message: "Synthetic export output prepare failed")
    }
    for line in ["[FAIL] prior batch must not leak", processingPhase, processingPhase, warningLine,
                 "MFB_PROGRESS={\"ignored\":true}", errorLine, "[FAIL] adjacent batch must not leak"] {
        sqlite3_reset(insertOutput)
        sqlite3_clear_bindings(insertOutput)
        guard line.withCString({ sqlite3_bind_text(insertOutput, 1, $0, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self)) }) == SQLITE_OK,
              sqlite3_step(insertOutput) == SQLITE_DONE else { throw HostError(message: "Synthetic export output insert failed") }
    }
    sqlite3_finalize(insertOutput)
    sqlite3_close(exportDB)
    let exportEntries = try HistoryStore.load(directory: directory).entries.filter { $0.stamp == "export" }
        .sorted { ($0.context?.output_sequence ?? -1) < ($1.context?.output_sequence ?? -1) }
    try require(exportEntries.count == 2, "Synthetic export batches merged")
    var unknownFinishedBoundary = exportEntries[0]
    unknownFinishedBoundary.finished = HistoryFinished(schema_version: 1, outcome: "failed", error: "synthetic failure",
                                                      output_sequence: nil, completed_with_file_errors: nil,
                                                      photos_quarantine_blocked: nil)
    unknownFinishedBoundary.outputUpperSequence = 6
    try require(unknownFinishedBoundary.outputEndSource == "next_batch_boundary",
                "A finished record without an output sequence fabricated terminal boundary provenance")
    unknownFinishedBoundary.outputUpperSequence = nil
    try require(unknownFinishedBoundary.outputEndSource == "snapshot_only",
                "An unknown finished boundary was promoted to an authoritative end sequence")
    let unidentifiedExport = HistoryEntry(id: "export:0", stamp: "export", audit: databaseURL, timestamp: "synthetic")
    try refuseExport({ _ = try HistoryStore.diagnosticArtifact(for: unidentifiedExport) },
                     "Diagnostic export guessed a batch without stored context and output boundaries")
    let databaseBeforeExport = try Data(contentsOf: databaseURL)
    let exportIssues = try HistoryStore.batchIssues(for: exportEntries[0])
    let ongoingIssues = try HistoryStore.batchIssues(for: exportEntries[1])
    try require(exportIssues.scannedRows == 4 && exportIssues.occurrences == 2
                && exportIssues.groups.map(\.phase) == ["processing", "processing"]
                && exportIssues.start == 2 && exportIssues.upper == 6 && exportIssues.endSource == "terminal_boundary"
                && ongoingIssues.scannedRows == 1 && ongoingIssues.occurrences == 1
                && ongoingIssues.endSource == "snapshot_only" && ongoingIssues.groups.first?.phase == nil,
                "Batch issue snapshots leaked adjacent batches or invented final boundaries and earlier phases")
    let artifact = try HistoryStore.diagnosticArtifact(for: exportEntries[0])
    guard let document = try JSONSerialization.jsonObject(with: artifact) as? [String: Any],
          let scope = document["scope"] as? [String: Any], let exportedSummary = document["summary"] as? [String: Any],
          let exportedImage = exportedSummary["img"] as? [String: Any],
          let exportedConfig = document["configuration"] as? [String: Any],
          let snapshots = exportedConfig["snapshots"] as? [[String: Any]],
          let workerLaunches = document["worker_launches"] as? [[String: Any]],
          let exportedRows = document["records"] as? [[String: Any]] else { throw HostError(message: "Diagnostic artifact schema is invalid") }
    try require(document["schema_version"] as? Int == 2 && document["authoritative_state"] as? Bool == false
                && document["run_id"] is NSNull && document["history_entry_id"] as? String == exportEntries[0].id
                && document["full_run_manifest"] as? Bool == false && scope["total_output_rows"] as? Int == 4
                && scope["retained_output_rows"] as? Int == 3 && scope["diagnostic_log_rows"] as? Int == 2
                && scope["phase_control_rows"] as? Int == 1 && scope["omitted_non_diagnostic_output_rows"] as? Int == 1
                && scope["end_source"] as? String == "terminal_boundary"
                && exportedImage["succeeded"] is NSNull && snapshots.count == 1
                && workerLaunches.count == 1 && workerLaunches[0]["invocation_id"] as? String == "synthetic-call-1"
                && workerLaunches[0]["arguments"] as? [String] == launchValue["arguments"] as? [String]
                && (workerLaunches[0]["process_observations"] as? [[String: Any]])?.count == 2
                && (workerLaunches[0]["process_observations"] as? [[String: Any]])?.last?["exit_code"] as? Int == 7
                && workerLaunches[0]["output_storage_state"] as? String == "committed"
                && (workerLaunches[0]["output_storage"] as? [String: Any])?["committed_records"] as? Int == 3
                && (workerLaunches[0]["output_storage"] as? [String: Any])?["committed_utf8_bytes"] as? Int == 27
                && document["output_storage_unbound_invalid"] as? Bool == false
                && (workerLaunches[0]["configuration"] as? [String: Any])?["package_version"] as? String == "0.12.0"
                && (snapshots[0]["sources"] as? [String: String])?["execution.error_mode"] == "CLI"
                && exportedRows.map({ $0["sequence"] as? Int }) == [3, 4, 6]
                && exportedRows[1]["line"] as? String == warningLine && exportedRows[2]["line"] as? String == errorLine
                && exportedRows[1]["phase"] as? String == "processing"
                && !String(decoding: artifact, as: UTF8.self).contains("must not leak"),
                "Diagnostic export mixed batches, inferred unknown counts, dropped exact messages, or misstated exclusions")
    let ongoingArtifact = try JSONSerialization.jsonObject(with: HistoryStore.diagnosticArtifact(for: exportEntries[1])) as? [String: Any]
    let ongoingScope = ongoingArtifact?["scope"] as? [String: Any]
    let ongoingRows = ongoingArtifact?["records"] as? [[String: Any]]
    let ongoingLaunch = (ongoingArtifact?["worker_launches"] as? [[String: Any]])?.first
    try require(ongoingArtifact?["summary"] is NSNull && ongoingArtifact?["finished"] is NSNull
                && ongoingScope?["known_end_sequence"] is NSNull && ongoingScope?["end_source"] as? String == "snapshot_only"
                && ongoingLaunch?["program_path"] is NSNull && ongoingLaunch?["configuration"] is NSNull
                && ongoingLaunch?["process_observations"] is NSNull
                && (ongoingLaunch?["binary"] as? [String: Any])?["blake3"] is NSNull
                && ongoingRows?.first?["phase"] is NSNull,
                "Ongoing diagnostic export invented a final state, counts, or phase")
    try require(try Data(contentsOf: databaseURL) == databaseBeforeExport, "Diagnostic export mutated its source database")
    let destination = directory.appendingPathComponent("diagnostic.json")
    let staged = try HistoryDiagnosticStaging.prepare(artifact, destination: destination)
    try require(!FileManager.default.fileExists(atPath: destination.path), "Staging exposed a partial diagnostic artifact")
    try staged.publish()
    let exportedPermissions = try FileManager.default.attributesOfItem(atPath: destination.path)[.posixPermissions] as? NSNumber
    try require(try Data(contentsOf: destination) == artifact && exportedPermissions?.intValue == 0o600,
                "Diagnostic publication changed the artifact or exposed it to other users")
    try refuseExport({ _ = try HistoryDiagnosticStaging.prepare(artifact, destination: destination) }, "Diagnostic export replaced an existing file")
    let linkDestination = directory.appendingPathComponent("diagnostic-link.json")
    try FileManager.default.createSymbolicLink(at: linkDestination, withDestinationURL: destination)
    try refuseExport({ _ = try HistoryDiagnosticStaging.prepare(artifact, destination: linkDestination) }, "Diagnostic export followed an existing link")
    let raceDestination = directory.appendingPathComponent("diagnostic-race.json")
    let racing = try HistoryDiagnosticStaging.prepare(artifact, destination: raceDestination)
    let sentinel = Data("synthetic destination preserved".utf8)
    try sentinel.write(to: raceDestination)
    try refuseExport({ try racing.publish() }, "Diagnostic export clobbered a file created after staging")
    try racing.discard()
    try require(try Data(contentsOf: raceDestination) == sentinel && Data(contentsOf: destination) == artifact,
                "Refused publication changed an existing destination")
    let gitFolder = directory.appendingPathComponent("synthetic-worktree")
    try FileManager.default.createDirectory(at: gitFolder, withIntermediateDirectories: false)
    try sentinel.write(to: gitFolder.appendingPathComponent(".git"))
    try refuseExport({ _ = try HistoryDiagnosticStaging.prepare(artifact, destination: gitFolder.appendingPathComponent("private.json")) },
                     "Diagnostic export wrote private state into a Git worktree")
    let alias = directory.appendingPathComponent("workspace-alias")
    try FileManager.default.createSymbolicLink(at: alias, withDestinationURL: gitFolder)
    try refuseExport({ _ = try HistoryDiagnosticStaging.prepare(artifact, destination: alias.appendingPathComponent("private.json")) },
                     "A directory alias bypassed the Git diagnostic export restriction")
    let lateGitFolder = directory.appendingPathComponent("late-worktree")
    try FileManager.default.createDirectory(at: lateGitFolder, withIntermediateDirectories: false)
    let lateGit = try HistoryDiagnosticStaging.prepare(artifact, destination: lateGitFolder.appendingPathComponent("private.json"))
    try sentinel.write(to: lateGitFolder.appendingPathComponent(".git"))
    try refuseExport({ try lateGit.publish() }, "A new Git worktree bypassed the final publication check")
    try lateGit.discard()
    var overlappingContextValue = exportContextValue
    overlappingContextValue["output_sequence"] = 4
    let overlappingContext = try payload("MFB_HISTORY_CONTEXT", overlappingContextValue)
    var boundaryDB: OpaquePointer?
    guard sqlite3_open_v2(databaseURL.path, &boundaryDB, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let boundaryDB else {
        throw HostError(message: "Synthetic export boundary open failed")
    }
    var boundaryUpdate: OpaquePointer?
    guard sqlite3_prepare_v2(boundaryDB, "UPDATE history_events SET event=? WHERE session_id='export' AND event=?", -1,
                            &boundaryUpdate, nil) == SQLITE_OK, let boundaryUpdate else {
        throw HostError(message: "Synthetic export boundary prepare failed")
    }
    for (replacement, previous) in [(overlappingContext, adjacentContext), (adjacentContext, overlappingContext)] {
        sqlite3_reset(boundaryUpdate)
        sqlite3_clear_bindings(boundaryUpdate)
        guard replacement.withCString({ sqlite3_bind_text(boundaryUpdate, 1, $0, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self)) }) == SQLITE_OK,
              previous.withCString({ sqlite3_bind_text(boundaryUpdate, 2, $0, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self)) }) == SQLITE_OK,
              sqlite3_step(boundaryUpdate) == SQLITE_DONE, sqlite3_changes(boundaryDB) == 1 else {
            throw HostError(message: "Synthetic export boundary update failed")
        }
        if replacement == overlappingContext {
            let overlapping = try HistoryStore.load(directory: directory).entries.first { $0.id == exportEntries[0].id }
            try require(overlapping?.issues.isEmpty == true && overlapping?.finished?.output_sequence == 6
                        && overlapping?.outputUpperSequence == 4,
                        "Overlapping export fixture did not isolate the contradictory batch boundary")
            try refuseExport({ _ = try HistoryStore.diagnosticArtifact(for: exportEntries[0]) },
                             "Diagnostic export included output beyond the next batch boundary")
            try refuseExport({ _ = try HistoryStore.batchIssues(for: exportEntries[0]) },
                             "Batch issues included output beyond a conflicting next-batch boundary")
        }
    }
    sqlite3_finalize(boundaryUpdate)
    sqlite3_close(boundaryDB)
    var activityExport: OpaquePointer?
    guard sqlite3_open_v2(databaseURL.path, &activityExport, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let activityExport else {
        throw HostError(message: "Synthetic Gate activity export open failed")
    }
    defer { sqlite3_close(activityExport) }
    guard sqlite3_exec(activityExport, #"UPDATE history_output SET line='MFB_GATE_ACTIVITY={"schema_version":1,"stage_id":"export-gate","gate":"local","check":"metadata","completed":3,"total":6,"state":"running"}' WHERE sequence=5"#, nil, nil, nil) == SQLITE_OK else {
        throw HostError(message: "Synthetic Gate activity export write failed")
    }
    let activityDocument = try JSONSerialization.jsonObject(with: HistoryStore.diagnosticArtifact(for: exportEntries[0])) as? [String: Any]
    let activityScope = activityDocument?["scope"] as? [String: Any]
    let activityRows = activityDocument?["records"] as? [[String: Any]]
    try require(activityScope?["total_output_rows"] as? Int == 4
                && activityScope?["retained_output_rows"] as? Int == 4
                && activityScope?["verification_activity_rows"] as? Int == 1
                && activityScope?["diagnostic_log_rows"] as? Int == 2
                && activityScope?["phase_control_rows"] as? Int == 1
                && activityScope?["omitted_non_diagnostic_output_rows"] as? Int == 0
                && activityRows?.contains(where: { $0["kind"] as? String == "verification_activity" && $0["sequence"] as? Int == 5 }) == true,
                "Diagnostic export discarded verification activity or counted it as a failed file")
    guard sqlite3_exec(activityExport, #"UPDATE history_output SET line='MFB_GATE_ACTIVITY={"schema_version":1,"stage_id":"export-inventory","gate":"local","check":"inventory","completed":0,"total":6,"state":"running"}' WHERE sequence=3; UPDATE history_output SET line='MFB_GATE_ACTIVITY={"schema_version":1,"stage_id":"export-inventory","gate":"local","check":"inventory","completed":0,"total":6,"state":"failed"}' WHERE sequence=5"#, nil, nil, nil) == SQLITE_OK else {
        throw HostError(message: "Synthetic inventory failure export write failed")
    }
    let inventoryDocument = try JSONSerialization.jsonObject(with: HistoryStore.diagnosticArtifact(for: exportEntries[0])) as? [String: Any]
    let inventoryScope = inventoryDocument?["scope"] as? [String: Any]
    let inventoryRows = inventoryDocument?["records"] as? [[String: Any]]
    try require(inventoryScope?["total_output_rows"] as? Int == 4
                && inventoryScope?["retained_output_rows"] as? Int == 4
                && inventoryScope?["verification_activity_rows"] as? Int == 2
                && inventoryScope?["diagnostic_log_rows"] as? Int == 2
                && inventoryScope?["phase_control_rows"] as? Int == 0
                && inventoryRows?.filter({ $0["kind"] as? String == "verification_activity" }).map({ $0["sequence"] as? Int }) == [3, 5],
                "Diagnostic export rejected a valid zero-check inventory failure or fabricated file counts")
    guard sqlite3_exec(activityExport, #"UPDATE history_output SET line='MFB_LOG_PHASE={"schema_version":1,"phase":"processing"}' WHERE sequence=3"#, nil, nil, nil) == SQLITE_OK else {
        throw HostError(message: "Synthetic export phase restoration failed")
    }
    guard sqlite3_exec(activityExport, "UPDATE history_output SET line='MFB_GATE_ACTIVITY={invalid}' WHERE sequence=5", nil, nil, nil) == SQLITE_OK else {
        throw HostError(message: "Synthetic invalid Gate activity write failed")
    }
    try refuseExport({ _ = try HistoryStore.diagnosticArtifact(for: exportEntries[0]) },
                     "Invalid Gate activity evidence exported a misleading artifact")
    guard sqlite3_exec(activityExport, "UPDATE history_output SET line='ordinary output omitted' WHERE sequence=5", nil, nil, nil) == SQLITE_OK else {
        throw HostError(message: "Synthetic Gate activity restoration failed")
    }
    var corruptExport: OpaquePointer?
    guard sqlite3_open_v2(databaseURL.path, &corruptExport, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let corruptExport else {
        throw HostError(message: "Synthetic export corruption open failed")
    }
    guard sqlite3_exec(corruptExport, "UPDATE history_output SET line='MFB_LOG_PHASE={invalid}' WHERE sequence=3", nil, nil, nil) == SQLITE_OK else {
        throw HostError(message: "Synthetic export corruption write failed")
    }
    sqlite3_close(corruptExport)
    try refuseExport({ _ = try HistoryDiagnosticStaging.prepare(HistoryStore.diagnosticArtifact(for: exportEntries[0]), destination: destination) },
                     "Invalid phase evidence exported a misleading diagnostic artifact")
    try refuseExport({ _ = try HistoryStore.batchIssues(for: exportEntries[0]) },
                     "Invalid phase evidence invented warning counts in a complete issue scan")
    var limitedExport: OpaquePointer?
    guard sqlite3_open_v2(databaseURL.path, &limitedExport, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let limitedExport else {
        throw HostError(message: "Synthetic export limit open failed")
    }
    guard sqlite3_exec(limitedExport, "UPDATE history_output SET line=CAST(zeroblob(\(HistoryStore.maximumOutputBytes + 1)) AS TEXT) WHERE sequence=3", nil, nil, nil) == SQLITE_OK else {
        throw HostError(message: "Synthetic export limit write failed")
    }
    sqlite3_close(limitedExport)
    try refuseExport({ _ = try HistoryStore.diagnosticArtifact(for: exportEntries[0]) }, "Oversized export evidence was silently omitted")
    try require(try Data(contentsOf: destination) == artifact
                && !FileManager.default.contentsOfDirectory(atPath: directory.path).contains(where: { $0.hasPrefix(".mfb-diagnostic-") }),
                "Failed diagnostic export altered its destination or left staging files")
    let coldDirectory = directory.appendingPathComponent("cold-wal", isDirectory: true)
    try FileManager.default.createDirectory(at: coldDirectory, withIntermediateDirectories: true)
    let coldDatabase = coldDirectory.appendingPathComponent("history.sqlite3")
    try writeDatabase([("cold-wal", [context, summary, completed])], schema: 2, destination: coldDatabase)
    var coldHandle: OpaquePointer?
    guard sqlite3_open_v2(coldDatabase.path, &coldHandle, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let coldHandle else {
        throw HostError(message: "Cold WAL fixture writer open failed")
    }
    var persist: Int32 = 1
    let preserveResult = sqlite3_file_control(coldHandle, "main", SQLITE_FCNTL_PERSIST_WAL, &persist)
    let coldWriteResult = sqlite3_exec(coldHandle, "PRAGMA journal_mode=WAL; UPDATE history_sessions SET updated_at='2026-10-12T09:00:00Z'", nil, nil, nil)
    let coldCloseResult = sqlite3_close(coldHandle)
    try require(preserveResult == SQLITE_OK && persist == 1 && coldWriteResult == SQLITE_OK && coldCloseResult == SQLITE_OK,
                "Cold WAL fixture did not retain writer-managed sidecars")
    let coldWAL = coldDatabase.path + "-wal"
    try require(FileManager.default.fileExists(atPath: coldWAL) && FileManager.default.fileExists(atPath: coldDatabase.path + "-shm"),
                "Closed history lost WAL sidecars required by read-only system SQLite")
    let coldBytes = try Data(contentsOf: coldDatabase)
    let coldWALBytes = try Data(contentsOf: URL(fileURLWithPath: coldWAL))
    let coldHistory = try HistoryStore.load(directory: coldDirectory)
    let coldAfter = try Data(contentsOf: coldDatabase)
    let coldWALAfter = try Data(contentsOf: URL(fileURLWithPath: coldWAL))
    try require(coldHistory.entries.count == 1 && coldHistory.entries[0].statusKey == "history.status.completed"
                && coldAfter == coldBytes && coldWALAfter == coldWALBytes,
                "Cold WAL read failed, changed outcomes, or wrote database/committed WAL bytes")
    var identityContext = outputContext
    identityContext["output_sequence"] = 0
    identityContext["run_id"] = "run-synthetic-1"
    let identityContextLine = try payload("MFB_HISTORY_CONTEXT", identityContext)
    var identityLaunch = launchValue
    identityLaunch["run_id"] = "run-synthetic-1"
    let identityLaunchLine = try payload("MFB_HISTORY_INVOCATION", identityLaunch)
    var identitySummary = summaryValue
    identitySummary["run_id"] = "run-synthetic-1"
    var identityMedia = media
    identityMedia["failed"] = 1
    identitySummary["img"] = identityMedia
    let exactPath = "relative/映像 🚀\nfile's.jpg"
    identitySummary["failed_files"] = [exactPath, "/synthetic/no-reason.jpg"]
    let identitySummaryLine = try payload("MFB_HISTORY_SUMMARY", identitySummary)
    let identityFinished = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "outcome": "failed", "error": "synthetic",
        "run_id": "run-synthetic-1", "output_sequence": 3])
    let identityEvents = [identityContextLine, identityLaunchLine, identitySummaryLine, identityFinished]
    let identityAudit = try parsed(identityEvents)
    try require(identityAudit.entries[0].issues.isEmpty && identityAudit.entries[0].context?.run_id == "run-synthetic-1",
                "Valid run identity did not bind the context, invocation, summary, and finished event")
    for rejectedSummary in [summary, try payload("MFB_HISTORY_SUMMARY", identitySummary.merging(["run_id": "other-run"]) { _, new in new })] {
        let invalid = try parsed([identityContextLine, rejectedSummary, identityFinished]).entries[0]
        try require(invalid.summary == nil && invalid.needsAttention, "Missing or mismatched run identity was accepted")
    }
    try require(try parsed(identityEvents + [identityContextLine]).entries.contains(where: { !$0.issues.isEmpty }),
                "A reused run identity silently opened another batch")
    var markerValue: [String: Any] = ["schema_version": 1, "pipeline": "img", "source_path": exactPath,
        "absolute_path": "/synthetic/absent/映像 🚀\nfile's.jpg", "message": "synthetic decoder failed\nno guessed root cause",
        "reason_code": "decoder_failed", "run_id": "run-synthetic-1", "invocation_id": "synthetic-call-1",
        "failure_phase": "encode_or_publish", "detected_format": "png"]
    let markerLine = try payload("MFB_FILE_FAILURE", markerValue)
    markerValue["message"] = "synthetic metadata failure"
    markerValue["reason_code"] = nil
    markerValue["failure_phase"] = nil
    markerValue["detected_format"] = nil
    let secondMarkerLine = try payload("MFB_FILE_FAILURE", markerValue)
    let identityEntry = identityAudit.entries[0]
    try require(try HistoryFileFailure.parse(markerLine, context: identityEntry.context!, invocations: identityEntry.invocations, pipeline: "IMG")?.source_path == exactPath,
                "File marker parser lost Unicode, newline, quotes, or the explicit invocation relation")
    var incompleteMarker = markerValue
    incompleteMarker["detected_format"] = "jpeg"
    incompleteMarker["failure_phase"] = "encode_or_publish"
    incompleteMarker["reason_code"] = "jpeg_missing_eoi"
    func retryGuidance(_ marker: [String: Any]) throws -> String? {
        try HistoryFileFailure.decode(payload("MFB_FILE_FAILURE", marker))?.retryGuidance
    }
    try require(try retryGuidance(incompleteMarker) == localized("history.file_failure.retry.incomplete_jpeg"),
                "A confirmed incomplete JPEG lost its retry condition")
    for key in ["detected_format", "failure_phase", "reason_code"] {
        var incompleteEvidence = incompleteMarker
        incompleteEvidence[key] = nil
        try require(try retryGuidance(incompleteEvidence) == localized("history.file_failure.retry.unknown"),
                    "Retry advice was inferred from incomplete evidence")
    }
    let cleanupMarker = markerValue.merging(["failure_phase": "source_cleanup", "reason_code": "cleanup_input_changed"]) { _, new in new }
    let cleanupLine = try payload("MFB_FILE_FAILURE", cleanupMarker)
    let cleanupFailure = try HistoryFileFailure.parse(cleanupLine,
        context: identityEntry.context!, invocations: identityEntry.invocations, pipeline: "IMG")
    try require(cleanupFailure?.failure_phase == .sourceCleanup && cleanupFailure?.source_path == exactPath
                && cleanupFailure?.userReason == localized("history.file_failure.reason.cleanup_input_changed"),
                "Source cleanup lost its independent phase, exact file identity or localized reason")
    for invalidMarker in [markerValue.merging(["run_id": "other-run"]) { _, new in new },
                          markerValue.merging(["invocation_id": "unknown-invocation"]) { _, new in new },
                          markerValue.merging(["pipeline": "vid"]) { _, new in new },
                          markerValue.merging(["detected_format": "guessed"]) { _, new in new },
                          markerValue.merging(["failure_phase": "guessed"]) { _, new in new },
                          markerValue.merging(["fingerprint": "guessed"]) { _, new in new },
                          markerValue.merging(["message": String(repeating: "x", count: 64 * 1024)]) { _, new in new }] {
        try refuseExport({ _ = try HistoryFileFailure.parse(payload("MFB_FILE_FAILURE", invalidMarker), context: identityEntry.context!, invocations: identityEntry.invocations, pipeline: "IMG") },
            "Malformed or unbound file failure evidence was accepted")
    }
    try writeDatabase([("file-reasons", identityEvents)], schema: 2)
    var reasonDB: OpaquePointer?
    guard sqlite3_open_v2(databaseURL.path, &reasonDB, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let reasonDB else {
        throw HostError(message: "Synthetic file failure database open failed")
    }
    func insertFailureLines(_ lines: [String], into database: OpaquePointer) throws {
        var query: OpaquePointer?
        guard sqlite3_prepare_v2(database, "INSERT INTO history_output(session_id,ts,pipeline,line) VALUES ('file-reasons','synthetic','IMG',?)", -1, &query, nil) == SQLITE_OK, let query else {
            throw HostError(message: "Synthetic file failure insert prepare failed")
        }
        defer { sqlite3_finalize(query) }
        for line in lines {
            sqlite3_reset(query)
            guard line.withCString({ sqlite3_bind_text(query, 1, $0, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self)) }) == SQLITE_OK,
                  sqlite3_step(query) == SQLITE_DONE else { throw HostError(message: "Synthetic file failure insert failed") }
        }
    }
    try insertFailureLines([markerLine, markerLine, secondMarkerLine], into: reasonDB)
    let reasonEntry = try HistoryStore.load(directory: directory).entries.first(where: { $0.stamp == "file-reasons" })!
    let reasonSnapshot = try Data(contentsOf: databaseURL)
    let reasonIssues = try HistoryStore.batchIssues(for: reasonEntry)
    try require(reasonIssues.fileFailures.count == 3 && reasonIssues.scannedRows == 3 && reasonEntry.summary?.img.failed == 1,
                "File failure log observations changed authoritative media outcome counts")
    var otherMarker = markerValue
    otherMarker["run_id"] = "run-synthetic-2"
    otherMarker["invocation_id"] = "synthetic-call-2"
    otherMarker["message"] = "synthetic decoder failed\nno guessed root cause"
    otherMarker["reason_code"] = "decoder_failed"
    otherMarker["failure_phase"] = "encode_or_publish"
    otherMarker["detected_format"] = "png"
    let sharedFailure = try HistoryFileFailure.decode(payload("MFB_FILE_FAILURE", otherMarker))!
    otherMarker["failure_phase"] = "local_verification"
    let changedPhase = try HistoryFileFailure.decode(payload("MFB_FILE_FAILURE", otherMarker))!
    otherMarker["message"] = "synthetic metadata failure"
    otherMarker["reason_code"] = "different-code"
    let changedCode = try HistoryFileFailure.decode(payload("MFB_FILE_FAILURE", otherMarker))!
    otherMarker["reason_code"] = nil
    otherMarker["failure_phase"] = nil
    otherMarker["absolute_path"] = "/other-root/file.jpg"
    let changedAbsolute = try HistoryFileFailure.decode(payload("MFB_FILE_FAILURE", otherMarker))!
    let comparisonIssues = HistoryStore.BatchIssues(groups: [], occurrences: 0,
        fileFailures: [sharedFailure, sharedFailure, changedPhase, changedCode, changedAbsolute], scannedRows: 5, start: 0, upper: 5,
        endSource: "snapshot_only")
    let failureComparison = try ProcessingHistoryPanel.renderFailureComparison([reasonIssues, comparisonIssues])
    try require(sharedFailure.failure_phase == .encodeOrPublish && changedPhase.failure_phase == .localVerification
                && sharedFailure.failure_phase != changedPhase.failure_phase && reasonIssues.fileFailures.contains(where: { $0.failure_phase == nil })
                && failureComparison.contains(localized("history.compare.failures.totals", 1, 1, 3))
                && failureComparison.contains(localized("history.compare.failures.observations", 2, 2))
                && failureComparison.contains(localized("history.file_failure.detail.phase", HistoryFileFailure.Phase.localVerification.label))
                && failureComparison.contains(exactPath) && failureComparison.contains(localized("history.compare.failures.note"))
                && failureComparison.contains(localized("history.batch_issues.scope_snapshot", Int64(5), Int64(0), Int64(5)))
                && reasonEntry.summary?.img.failed == 1,
                "Reason comparison merged codes/absolute paths, compared run IDs, or invented failed-file counts")
    func structuredFixture(_ failures: [HistoryFileFailure]) -> HistoryStore.BatchIssues {
        HistoryStore.BatchIssues(groups: [], occurrences: 0, fileFailures: failures,
            scannedRows: Int64(failures.count), start: 0, upper: Int64(failures.count), endSource: "snapshot_only")
    }
    func observation(_ path: String = "/synthetic/é.jpg", absolute: String? = "/synthetic/é.jpg",
                     code: String? = "jpeg_missing_eoi", phase: HistoryFileFailure.Phase? = .encodeOrPublish,
                     message: String = "error at byte 1024") -> HistoryFileFailure {
        HistoryFileFailure(schema_version: 1, pipeline: "img", source_path: path, absolute_path: absolute,
                           message: message, run_id: "run", invocation_id: "invocation", reason_code: code, failure_phase: phase)
    }
    let firstObservation = observation()
    let secondObservation = observation(message: "different details in a later run")
    let structuredComparison = try ProcessingHistoryPanel.renderFailureComparison([
        structuredFixture([firstObservation, firstObservation, observation(code: nil)]),
        structuredFixture([secondObservation, observation(code: "jpeg_lossless_encode_unavailable"),
                           observation(phase: .localVerification), observation(absolute: nil)])
    ])
    let structuredSections = structuredComparison.components(separatedBy: localized("history.compare.failures.exact"))
    try require(structuredSections.count == 2
                && structuredSections[0].contains(localized("history.compare.failures.structured"))
                && structuredSections[0].contains(localized("history.compare.failures.structured.incomplete", 1, 1))
                && structuredSections[0].contains(localized("history.compare.failures.totals", 1, 0, 2))
                && structuredSections[0].contains(localized("history.compare.failures.observations", 2, 1))
                && !structuredSections[0].contains(firstObservation.message)
                && structuredSections[1].contains(localized("history.compare.failures.totals", 0, 2, 4))
                && structuredSections[1].contains(firstObservation.message)
                && structuredSections[1].contains(secondObservation.message),
                "Structured reason comparison discarded exact observations or merged different phases or codes")
    var differentFormat = firstObservation
    differentFormat.detected_format = .png
    for distinct in [
        differentFormat,
        observation("/synthetic/e\u{301}.jpg"),
        observation(absolute: "/synthetic/e\u{301}.jpg")
    ] {
        let comparison = try ProcessingHistoryPanel.renderFailureComparison([
            structuredFixture([firstObservation]), structuredFixture([distinct])
        ])
        let separate = localized("history.compare.failures.totals", 0, 1, 1)
        try require(comparison.components(separatedBy: separate).count == 3,
                    "Different file paths or content formats merged separate failure observations")
    }
    let unstructuredComparison = try ProcessingHistoryPanel.renderFailureComparison([
        structuredFixture([observation(phase: nil)]), structuredFixture([observation(code: nil)])
    ])
    try require(!unstructuredComparison.contains(localized("history.compare.failures.structured"))
                && unstructuredComparison.contains(localized("history.compare.failures.exact")),
                "Legacy observations appeared as structured reasons or lost exact details")
    let boundedInputs = 64
    func boundedComparison(padding: Int) throws -> String {
        let details = String(repeating: "x", count: padding)
        let failures = (0..<boundedInputs).map { index in
            let path = "/synthetic/bounded-\(index).jpg"
            return observation(path, absolute: path, message: "details " + details)
        }
        return try ProcessingHistoryPanel.renderFailureComparison([
            structuredFixture(failures), structuredFixture([])
        ])
    }
    let sampleComparison = try boundedComparison(padding: 0)
    let exactHeading = localized("history.compare.failures.exact")
    let header = sampleComparison.components(separatedBy: localized("history.compare.failures.structured"))[0]
    let exactContent = sampleComparison.components(separatedBy: exactHeading)[1]
    let exactOverhead = header.utf8.count + exactHeading.utf8.count + exactContent.utf8.count
    let bytesPerObservation = (HistoryStore.maximumOutputBytes - exactOverhead - 16) / boundedInputs
    let boundedFailureComparison = try boundedComparison(padding: bytesPerObservation)
    try require(boundedFailureComparison.contains(exactHeading) && boundedFailureComparison.contains("/synthetic/bounded-63.jpg")
                && !boundedFailureComparison.contains(localized("history.compare.failures.structured"))
                && boundedFailureComparison.utf8.count <= HistoryStore.maximumOutputBytes,
                "Optional phase-and-code groups discarded an exact comparison that fit the output limit")
    let oversizedReasons = (0...1_000).map { index in
        HistoryFileFailure(schema_version: 1, pipeline: "img", source_path: "/synthetic/\(index).jpg", absolute_path: nil,
                           message: "synthetic", run_id: "run", invocation_id: "invocation", reason_code: nil)
    }
    let oversizedComparison = HistoryStore.BatchIssues(groups: [], occurrences: 0, fileFailures: oversizedReasons,
        scannedRows: 1_001, start: 0, upper: 1_001, endSource: "terminal_boundary")
    try refuseExport({ _ = try ProcessingHistoryPanel.renderFailureComparison([reasonIssues, oversizedComparison]) },
                     "Oversized comparison displayed a misleading partial result")
    let largeReasons = (0..<40).map { index in
        HistoryFileFailure(schema_version: 1, pipeline: "img", source_path: "/synthetic/large-\(index).jpg", absolute_path: nil,
                           message: String(repeating: "x", count: 60 * 1_024), run_id: "run", invocation_id: "invocation", reason_code: nil)
    }
    let largeComparison = HistoryStore.BatchIssues(groups: [], occurrences: 0, fileFailures: largeReasons,
        scannedRows: 40, start: 0, upper: 40, endSource: "terminal_boundary")
    try refuseExport({ _ = try ProcessingHistoryPanel.renderFailureComparison([reasonIssues, largeComparison]) },
                     "Comparison text overflow displayed a misleading partial result")
    try MainActor.assumeIsolated {
        try ProcessingHistoryPanel(directory: directory).validateFailureComparisonForSelfTest(reasonEntry,
            results: [reasonIssues, comparisonIssues])
    }
    let reasonDocument = try JSONSerialization.jsonObject(with: HistoryStore.diagnosticArtifact(for: reasonEntry)) as? [String: Any]
    try require(reasonDocument?["run_id"] as? String == "run-synthetic-1"
                && (reasonDocument?["scope"] as? [String: Any])?["file_failure_observation_rows"] as? Int == 3
                && (reasonDocument?["records"] as? [[String: Any]])?.allSatisfy({ $0["kind"] as? String == "file_failure_observation" }) == true,
                "Diagnostic export omitted exact failure observations or confused run and entry identity")
    try MainActor.assumeIsolated { try ProcessingHistoryPanel(directory: directory).validateFileReasonsForSelfTest(reasonEntry, issues: reasonIssues) }
    try require(try Data(contentsOf: databaseURL) == reasonSnapshot, "File failure scan, export, or GUI mutated history")
    guard sqlite3_exec(reasonDB, "UPDATE history_output SET line='MFB_FILE_FAILURE={invalid}' WHERE sequence=1", nil, nil, nil) == SQLITE_OK else {
        throw HostError(message: "Synthetic file failure corruption failed")
    }
    try refuseExport({ _ = try HistoryStore.batchIssues(for: reasonEntry) }, "Malformed file failure evidence appeared as zero observations")
    try refuseExport({ _ = try HistoryStore.diagnosticArtifact(for: reasonEntry) }, "Malformed file failure evidence was silently excluded from export")
    sqlite3_close(reasonDB)
    try writeDatabase([("file-reasons", identityEvents)], schema: 2)
    var cleanupDB: OpaquePointer?
    guard sqlite3_open_v2(databaseURL.path, &cleanupDB, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let cleanupDB else {
        throw HostError(message: "Synthetic cleanup failure database open failed")
    }
    try insertFailureLines([markerLine, secondMarkerLine, cleanupLine], into: cleanupDB)
    sqlite3_close(cleanupDB)
    let cleanupEntry = try HistoryStore.load(directory: directory).entries.first(where: { $0.stamp == "file-reasons" })!
    let cleanupIssues = try HistoryStore.batchIssues(for: cleanupEntry)
    try require(cleanupIssues.fileFailures.contains(where: { $0 == cleanupFailure })
                && cleanupEntry.summary?.img.failed == 1,
                "Reopening history lost the file-linked cleanup failure or changed conversion counts")
    let cleanupOnlyFailureEnd = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "outcome": "failed",
        "error": "synthetic", "run_id": "run-synthetic-1", "output_sequence": 1])
    try writeDatabase([("file-reasons", [identityContextLine, identityLaunchLine, identitySummaryLine, cleanupOnlyFailureEnd])], schema: 2)
    var cleanupOnlyDB: OpaquePointer?
    guard sqlite3_open_v2(databaseURL.path, &cleanupOnlyDB, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK,
          let cleanupOnlyDB else { throw HostError(message: "Synthetic cleanup/failure database open failed") }
    try insertFailureLines([cleanupLine], into: cleanupOnlyDB)
    sqlite3_close(cleanupOnlyDB)
    guard let cleanupOnlyEntry = try HistoryStore.load(directory: directory).entries.first(where: { $0.stamp == "file-reasons" }) else {
        throw HostError(message: "Synthetic cleanup/failure history was not found")
    }
    let cleanupOnlyIssues = try HistoryStore.batchIssues(for: cleanupOnlyEntry)
    try MainActor.assumeIsolated {
        try ProcessingHistoryPanel(directory: directory).validateCleanupDoesNotExplainFailureForSelfTest(cleanupOnlyEntry, issues: cleanupOnlyIssues)
    }
    var successfulCleanupSummary = identitySummary
    successfulCleanupSummary["img"] = media
    successfulCleanupSummary["failed_files"] = []
    let successfulCleanupEnd = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "outcome": "completed",
        "error": NSNull(), "run_id": "run-synthetic-1", "output_sequence": 1])
    try writeDatabase([("file-reasons", [identityContextLine, identityLaunchLine,
        try payload("MFB_HISTORY_SUMMARY", successfulCleanupSummary), successfulCleanupEnd])], schema: 2)
    var successfulCleanupDB: OpaquePointer?
    guard sqlite3_open_v2(databaseURL.path, &successfulCleanupDB, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK,
          let successfulCleanupDB else { throw HostError(message: "Synthetic cleanup-only database open failed") }
    try insertFailureLines([cleanupLine], into: successfulCleanupDB)
    sqlite3_close(successfulCleanupDB)
    guard let successfulCleanupEntry = try HistoryStore.load(directory: directory).entries.first(where: { $0.stamp == "file-reasons" }) else {
        throw HostError(message: "Synthetic cleanup-only history was not found")
    }
    let successfulCleanupIssues = try HistoryStore.batchIssues(for: successfulCleanupEntry)
    try MainActor.assumeIsolated {
        try withHistorySelfTestLanguages { issueTitle, failedTitle in
            try ProcessingHistoryPanel(directory: directory).validateCleanupIssueForSelfTest(successfulCleanupEntry,
                issues: successfulCleanupIssues, issueTitle: issueTitle, failedTitle: failedTitle)
        }
    }
    let linkedLaunch = try payload("MFB_HISTORY_INVOCATION", identityLaunch.merging(["invocation_id": "synthetic-call-2"]) { _, new in new })
    let sequenceFinished = try payload("MFB_HISTORY_FINISHED", ["schema_version": 1, "outcome": "failed", "error": "synthetic",
        "run_id": "run-synthetic-1", "output_sequence": 7])
    try writeDatabase([("file-reasons", [identityContextLine, identityLaunchLine, linkedLaunch, identitySummaryLine, sequenceFinished])], schema: 2)
    do {
        var sequenceDB: OpaquePointer?
        guard sqlite3_open_v2(databaseURL.path, &sequenceDB, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let sequenceDB else {
            throw HostError(message: "Synthetic failure sequence database open failed")
        }
        defer { sqlite3_close(sequenceDB) }
        let first = try payload("MFB_FILE_FAILURE", markerValue.merging(["message": "z first recorded failure",
            "failure_phase": "encode_or_publish", "reason_code": "decoder_failed"]) { _, new in new })
        let second = try payload("MFB_FILE_FAILURE", markerValue.merging(["message": "a second recorded failure"]) { _, new in new })
        let linked = markerValue.merging(["invocation_id": "synthetic-call-2", "failure_phase": "local_verification",
            "reason_code": "synthetic_linked_reason"]) { _, new in new }
        let unrelated = linked.merging(["absolute_path": "/synthetic/another-root/file.jpg",
            "reason_code": "synthetic_unrelated_reason"]) { _, new in new }
        var unidentified = linked
        unidentified["absolute_path"] = nil
        unidentified["reason_code"] = "synthetic_unbound_reason"
        try insertFailureLines([first, second, first, cleanupLine, try payload("MFB_FILE_FAILURE", linked),
            try payload("MFB_FILE_FAILURE", unrelated), try payload("MFB_FILE_FAILURE", unidentified)], into: sequenceDB)
    }
    let sequenceEntry = try HistoryStore.load(directory: directory).entries.first(where: { $0.stamp == "file-reasons" })!
    let sequenceIssues = try HistoryStore.batchIssues(for: sequenceEntry)
    try require(sequenceIssues.fileFailures.map(\.outputSequence) == [1, 2, 3, 4, 5, 6, 7],
                "SQLite failure observations lost their actual row sequence")
    try MainActor.assumeIsolated {
        try ProcessingHistoryPanel(directory: directory).validateFailureSequenceForSelfTest(sequenceEntry, issues: sequenceIssues)
    }
    var ignoredSummary = identitySummary
    var ignoredMedia = identityMedia
    ignoredMedia["ignored"] = 2
    ignoredSummary["img"] = ignoredMedia
    let ignoredFinished: [String: Any] = ["schema_version": 1, "outcome": "failed", "error": "synthetic",
        "run_id": "run-synthetic-1", "output_sequence": 4]
    let ignoredEvents = [identityContextLine, identityLaunchLine,
        try payload("MFB_HISTORY_SUMMARY", ignoredSummary), try payload("MFB_HISTORY_FINISHED", ignoredFinished)]
    var ignoredValue: [String: Any] = ["schema_version": 1, "pipeline": "img", "run_id": "run-synthetic-1",
        "invocation_id": "synthetic-call-1", "source_path": "ignored/映像\nfile's.png",
        "absolute_path": "/synthetic/absent/映像\nfile's.png", "reason_code": "outside_current_policy_scope",
        "message": "Synthetic policy scope observation", "ordinal": 1, "total": 2]
    let firstIgnoredLine = try payload("MFB_FAST_IMG_IGNORED", ignoredValue)
    let firstIgnored = try HistoryIgnoredSource.decode(firstIgnoredLine)!
    ignoredValue["source_path"] = "ignored/live.heic"
    ignoredValue["absolute_path"] = "/synthetic/absent/live.heic"
    ignoredValue["reason_code"] = "live_photo_pair_member"
    ignoredValue["message"] = "Synthetic Live Photo policy observation"
    ignoredValue["ordinal"] = 2
    let secondIgnoredLine = try payload("MFB_FAST_IMG_IGNORED", ignoredValue)
    let secondIgnored = try HistoryIgnoredSource.decode(secondIgnoredLine)!
    let ignoredRecords = try HistoryIgnoredSource.reconcile([firstIgnored, secondIgnored, firstIgnored], expected: 2)
    try require(ignoredRecords.count == 2 && ignoredRecords[0].source_path.utf8.elementsEqual(firstIgnored.source_path.utf8),
                "Repeated ignored observations inflated counts or changed the exact source path")
    for (values, expected) in [([firstIgnored], 2), ([firstIgnored, secondIgnored], 3), ([], 2)] {
        try refuseExport({ _ = try HistoryIgnoredSource.reconcile(values, expected: expected) }, "Missing ignored evidence appeared as a matched inventory")
    }
    try refuseExport({ _ = try HistoryIgnoredSource.reconcile([], expected: nil) }, "Missing ignored count became zero")
    try require(try HistoryIgnoredSource.reconcile([], expected: 0).isEmpty, "An explicit zero ignored count required invented file records")
    var conflictingIgnored = ignoredValue
    conflictingIgnored["ordinal"] = 1
    let conflictingIgnoredRecord = try HistoryIgnoredSource.decode(payload("MFB_FAST_IMG_IGNORED", conflictingIgnored))!
    try refuseExport({ _ = try HistoryIgnoredSource.reconcile([firstIgnored, secondIgnored, conflictingIgnoredRecord], expected: 2) }, "A conflicting ordinal replaced recorded ignored evidence")
    conflictingIgnored["ordinal"] = 2
    conflictingIgnored["source_path"] = firstIgnored.source_path
    let duplicatePath = try HistoryIgnoredSource.decode(payload("MFB_FAST_IMG_IGNORED", conflictingIgnored))!
    try refuseExport({ _ = try HistoryIgnoredSource.reconcile([firstIgnored, duplicatePath], expected: 2) }, "Duplicate ignored paths inflated the classified inventory")
    for invalid in [ignoredValue.merging(["source_path": "../escape.png"]) { _, new in new },
                    ignoredValue.merging(["total": 1]) { _, new in new },
                    ignoredValue.merging(["schema_version": 2]) { _, new in new },
                    ignoredValue.merging(["guessed_stage": "safe"]) { _, new in new }] {
        try refuseExport({ _ = try HistoryIgnoredSource.decode(payload("MFB_FAST_IMG_IGNORED", invalid)) }, "Invalid ignored marker was accepted")
    }
    try writeDatabase([("ignored", ignoredEvents)], schema: 2)
    var ignoredDB: OpaquePointer?
    guard sqlite3_open_v2(databaseURL.path, &ignoredDB, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let ignoredDB else {
        throw HostError(message: "Synthetic ignored database open failed")
    }
    func insertIgnoredOutput(_ line: String) throws {
        var query: OpaquePointer?
        guard sqlite3_prepare_v2(ignoredDB, "INSERT INTO history_output(session_id,ts,pipeline,line) VALUES ('ignored','synthetic','IMG',?)", -1, &query, nil) == SQLITE_OK,
              let query else { throw HostError(message: "Synthetic ignored output prepare failed") }
        defer { sqlite3_finalize(query) }
        guard line.withCString({ sqlite3_bind_text(query, 1, $0, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self)) }) == SQLITE_OK,
              sqlite3_step(query) == SQLITE_DONE else { throw HostError(message: "Synthetic ignored output insert failed") }
    }
    for line in [firstIgnoredLine, secondIgnoredLine, firstIgnoredLine, "ordinary output with embedded MFB_FAST_IMG_IGNORED= text"] { try insertIgnoredOutput(line) }
    guard let ignoredEntry = try HistoryStore.load(directory: directory).entries.first(where: { $0.stamp == "ignored" }) else {
        throw HostError(message: "The synthetic ignored batch is absent")
    }
    let ignoredSnapshot = try Data(contentsOf: databaseURL)
    let ignoredIssues: HistoryStore.BatchIssues
    do { ignoredIssues = try HistoryStore.batchIssues(for: ignoredEntry, ignoredOnly: true) }
    catch { throw HostError(message: "Initial ignored inventory read failed: \(error.localizedDescription); audit issues: \(ignoredEntry.issues.joined(separator: "; "))") }
    try require(ignoredIssues.scannedRows == 3 && ignoredIssues.ignoredSources.count == 2 && ignoredIssues.fileFailures.isEmpty,
                "Ignored-only scan included unrelated text, inflated repeats or mixed failure records")
    let ignoredDocument = try JSONSerialization.jsonObject(with: HistoryStore.diagnosticArtifact(for: ignoredEntry)) as? [String: Any]
    try require((ignoredDocument?["ignored_inventory"] as? [String: Any])?["state"] as? String == "matches_reported_total"
                && (ignoredDocument?["scope"] as? [String: Any])?["ignored_source_observation_rows"] as? Int == 3
                && (ignoredDocument?["records"] as? [[String: Any]])?.count == 3,
                "Ignored export lost original observations or substituted observation count for item count")
    try MainActor.assumeIsolated { try ProcessingHistoryPanel(directory: directory).validateIgnoredForSelfTest(ignoredEntry, records: ignoredIssues.ignoredSources) }
    try require(try Data(contentsOf: databaseURL) == ignoredSnapshot, "Ignored history inspection changed the stored database")
    guard sqlite3_exec(ignoredDB, "UPDATE history_output SET line=zeroblob(2097153) WHERE sequence=4", nil, nil, nil) == SQLITE_OK else {
        throw HostError(message: "Synthetic unrelated large output update failed")
    }
    try require(try HistoryStore.batchIssues(for: ignoredEntry, ignoredOnly: true).ignoredSources.count == 2,
                "Ignored inventory unnecessarily read unrelated oversized output")
    guard sqlite3_exec(ignoredDB, "UPDATE history_output SET line='MFB_FAST_IMG_IGNORED={invalid}' WHERE sequence=1", nil, nil, nil) == SQLITE_OK else {
        throw HostError(message: "Synthetic ignored corruption failed")
    }
    try refuseExport({ _ = try HistoryStore.batchIssues(for: ignoredEntry, ignoredOnly: true) }, "Malformed ignored record became a complete list")
    sqlite3_close(ignoredDB)
    do {
        var cleanupContext = identityContext
        cleanupContext["mode"] = "fast-img"
        cleanupContext["output"] = "/synthetic/output"
        cleanupContext["shortest_path"] = true
        var finish = ignoredFinished
        finish["output_sequence"] = 0
        let receipt: [String: Any] = ["schema_version": 1, "run_id": "run-synthetic-1", "output_path": "/synthetic/output",
            "outcome": "failed", "removed_files": 2, "already_absent_files": 0, "pruned_directories": NSNull(),
            "error": "synthetic directory permission denied"]
        let context = try payload("MFB_HISTORY_CONTEXT", cleanupContext)
        let end = try payload("MFB_HISTORY_FINISHED", finish)
        let cleanup = try payload("MFB_HISTORY_OUTPUT_CLEANUP", receipt)
        try writeDatabase([("cleanup", [context, identitySummaryLine, cleanup, end])], schema: 2)
        let entry = try HistoryStore.load(directory: directory).entries.first(where: { $0.stamp == "cleanup" })!
        let before = try Data(contentsOf: databaseURL)
        let document = try JSONSerialization.jsonObject(with: HistoryStore.diagnosticArtifact(for: entry)) as? [String: Any]
        let exported = document?["output_cleanup"] as? [String: Any]
        let rows = exported?["receipts"] as? [[String: Any]]
        try require(exported?["state"] as? String == "recorded" && rows?.count == 1
                    && rows?.first?["removed_files"] as? Int == 2 && rows?.first?["pruned_directories"] is NSNull
                    && rows?.first?["error"] as? String == receipt["error"] as? String
                    && Data(contentsOf: databaseURL) == before,
                    "Read-only diagnostic export lost partial cleanup evidence or changed its database")
        var conflicting = receipt
        conflicting["removed_files"] = 3
        try writeDatabase([("cleanup", [context, identitySummaryLine, cleanup,
            try payload("MFB_HISTORY_OUTPUT_CLEANUP", conflicting), end])], schema: 2)
        try refuseExport({ _ = try HistoryStore.diagnosticArtifact(for: entry) },
                         "Conflicting output cleanup evidence exported a successful diagnostic")
    }
    try writeDatabase([("planned-xmp", unstartedXMPEvents)], schema: 2)
    guard let unstartedEntry = try HistoryStore.load(directory: directory).entries.first(where: { $0.stamp == "planned-xmp" })
        else { throw HostError(message: "Missing synthetic XMP queue") }
    let unstartedDocument = try JSONSerialization.jsonObject(with: HistoryStore.diagnosticArtifact(for: unstartedEntry)) as? [String: Any]
    let unstartedQueue = unstartedDocument?["standard_media_queue"] as? [String: Any]
    let unstartedPlans = unstartedQueue?["planned_xmp_by_file"] as? [[String: Any]]
    let unstartedXMP = (unstartedPlans?.first?["observation"] as? [String: Any])?["present"] as? [String: Any]
    let unstartedFidelity = (unstartedQueue?["planned_img_fidelity_by_file"] as? [[String: String]])?.first
    try require(unstartedFidelity?["source_format"] == "png" && unstartedFidelity?["source_semantics"] == "confirmed_lossless"
                && unstartedFidelity?["invocation_id"] == "call-1" && unstartedFidelity?["source"] == unstartedPlans?.first?["source"] as? String,
                "Reopened history lost the unstarted IMG source constraint")
    try require(unstartedDocument?["worker_launches"] is NSNull && unstartedQueue?["confirmed_not_started"] as? Int == 1
                && unstartedXMP?["source"] as? String == "/synthetic/input/A.PNG.XmP"
                && unstartedXMP?["content_blake3"] as? String == String(repeating: "b", count: 64),
                "Reopened diagnosis lost the planned sidecar or invented a worker launch")
    try writeDatabase([("test", [context, summary, completed])], schema: 99)
    let futureDatabase = try Data(contentsOf: databaseURL)
    try requireReadFailure("Unsupported database schema appeared successful")
    try require(try Data(contentsOf: databaseURL) == futureDatabase, "History reader migrated an unsupported schema")
    try Data("synthetic corrupt database".utf8).write(to: databaseURL)
    try requireReadFailure("Corrupt database fell back to successful legacy evidence")
    try FileManager.default.removeItem(at: databaseURL)
    _ = try HistoryStore.load(directory: directory)
    try require(!FileManager.default.fileExists(atPath: databaseURL.path), "History reader created an absent database")
}
