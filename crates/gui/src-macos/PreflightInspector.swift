import AppKit

/// Scan-time JXL constraints for an IMG input. No encoder or verification result is implied.
struct ImgFidelityPlanEvidence: Decodable {
    let source_format: String
    let source_semantics: String

    var valid: Bool {
        switch source_format {
        case "jpeg": return source_semantics == "jpeg_reconstruction"
        case "png": return source_semantics == "confirmed_lossless"
        case "heic", "heif", "avif", "webp", "gif", "bmp", "jxl", "tiff", "qoi", "jp2", "ico", "exr",
             "flif", "psd", "pnm", "dds", "mp4", "mov", "mkv", "webm":
            return source_semantics == "unknown"
        default: return false
        }
    }

    var description: String { localized("img.fidelity.plan." + source_semantics, source_format.uppercased()) }
}

private enum PreflightXmpXml: String, Decodable {
    case checked, rejected, unavailable
}

private struct PreflightEntry: Decodable {
    let relative_path: String
    let route: String
    let selected: Bool
    let bytes: UInt64
    let content_blake3: String
    let xmp_xml: PreflightXmpXml?
    let img_fidelity: ImgFidelityPlanEvidence?
    let source_leaf_symlink: Bool?
    let suspected_wrapper_or_inspection_failed: Bool?
    let action: String
    let reason: String
}

private struct PreflightRelationship: Decodable {
    let kind: String
    let source_relative_path: String
    let match_basis: String
    let status: String
    let candidate_relative_paths: [String]
    let candidate_count: Int
    let candidates_truncated: Bool
    let verified: Bool
}

private struct PreflightPlan: Decodable {
    let input: String
    let input_kind: String?
    let output_requested: String?
    let in_place_requested: Bool
    let files_discovered: Int
    let selected_images: Int
    let selected_videos: Int
    let filtered_media: Int
    let sidecars: Int
    let other_files: Int
    let excluded_non_regular_count: Int?
    let selected_media_bytes: UInt64
    let entries: [PreflightEntry]
    let single_file_xmp, single_file_aae: PreflightSingleFileSidecar?
    let relationships: [PreflightRelationship]
    let storage: PreflightStorage
    let storage_scope: String?
    let disk_admission: PreflightDiskAdmission?

    var conditionalCopyBytes: UInt64? {
        var total: UInt64 = 0
        for entry in entries where entry.action == "copy_after_success" {
            let (sum, overflow) = total.addingReportingOverflow(entry.bytes)
            if overflow { return nil }
            total = sum
        }
        return total
    }

    var largestRoundtripJPEGBytes: UInt64? {
        entries.lazy.filter { $0.selected && $0.action == "submit_img"
            && $0.img_fidelity?.source_semantics == "jpeg_reconstruction" }.map(\.bytes).max()
    }
}

private struct PreflightSingleFileSidecar: Decodable {
    let status: String
    let candidate_relative_path: String?
}

private struct PreflightDiskAdmission: Decodable {
    let status: String
    let minimum_free_bytes: UInt64?
}

struct PreflightStorage: Decodable {
    let status: String
    let directory: String?
    let available_bytes: UInt64?
    let diagnostic: String?

    var valid: Bool {
        switch status {
        case "observed":
            return directory.map(FastImgDeliveryReceipt.absolute) == true
                && available_bytes != nil && diagnostic == nil
        case "unknown":
            return directory == nil && available_bytes == nil
                && diagnostic.map { !$0.isEmpty && !$0.contains("\0") } == true
        default:
            return false
        }
    }
}

private struct PreflightWorker: Decodable {
    let name: String
    let path: String
    let status: String
    let bytes: UInt64?
    let executable_check: String
}

private struct PreflightHostMemory: Decodable {
    let available_bytes: UInt64
    let total_bytes: UInt64
}

func xmpFilenameKey(_ path: String, removingExtension: Bool) -> Data {
    let bytes = Data(path.utf8)
    let filename = bytes.lastIndex(of: 47).map { bytes.index(after: $0) } ?? bytes.startIndex
    let suffix = removingExtension ? bytes[filename...].lastIndex(of: 46).flatMap { $0 > filename ? $0 : nil } : nil
    var key = Data(bytes[..<filename])
    key.append(contentsOf: String(decoding: bytes[filename..<(suffix ?? bytes.endIndex)], as: UTF8.self).lowercased().utf8)
    return key
}

private struct PreflightSnapshot: Decodable {
    struct OverviewEstimates: Decodable {
        let conditional_copy_bytes: UInt64?
        let largest_roundtrip_jpeg_bytes: UInt64?
    }
    let overview_estimates: OverviewEstimates?
    var isOverview: Bool { scope == "launcher_routing_overview" }
    let host_memory: PreflightHostMemory?
    let schema_version: Int
    let scope: String
    let read_only: Bool
    let execution_started: Bool
    let plans: [PreflightPlan]
    let workers: [PreflightWorker]
    let launcher_minimum_free_bytes: UInt64?
    let scratch_storage: PreflightStorage?

    private static func require(_ value: Bool, _ field: String) throws {
        guard value else { throw NSError(domain: "MFBPreflight", code: 1,
            userInfo: [NSLocalizedDescriptionKey: "Invalid preflight report: \(field)"]) }
    }

    private static func keys(_ object: [String: Any], _ expected: [String]) throws {
        try require(Set(object.keys) == Set(expected), "missing or unknown fields")
    }

    private static func pathKey(_ path: String) -> Data { Data(path.utf8) }
    private static func stemKey(_ path: String) -> Data {
        pathKey((path as NSString).deletingPathExtension)
    }

    private static func liveStemKey(_ path: String) -> Data {
        let bytes = pathKey(path)
        let filename = bytes.lastIndex(of: 47).map { bytes.index(after: $0) } ?? bytes.startIndex
        let suffix = bytes[filename...].lastIndex(of: 46).flatMap { $0 > filename ? $0 : nil }
        var key = Data(bytes[..<filename])
        key.append(contentsOf: bytes[filename..<(suffix ?? bytes.endIndex)].map { (65...90).contains($0) ? $0 + 32 : $0 })
        return key
    }

    private static func validRelativePath(_ path: String) -> Bool {
        !path.isEmpty && !path.hasPrefix("/") && !path.contains("\0")
            && path.split(separator: "/", omittingEmptySubsequences: false)
                .allSatisfy { !$0.isEmpty && $0 != "." && $0 != ".." }
    }

    static func decode(_ data: Data, expectedInput: String) throws -> PreflightSnapshot {
        try require(!data.isEmpty && data.count <= 1_048_576, "report exceeds 1 MiB")
        guard let object = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              let schema = object["schema_version"] as? Int,
              let plans = object["plans"] as? [[String: Any]],
              let workers = object["workers"] as? [[String: Any]] else {
            try require(false, "report shape")
            throw NSError(domain: "MFBPreflight", code: 1)
        }
        try require((3...20).contains(schema), "unsupported preflight schema")
        var reportKeys = ["schema_version", "scope", "read_only", "execution_started", "plans", "workers"]
        if schema == 17 {
            reportKeys.append("overview_estimates")
            guard let estimates = object["overview_estimates"] as? [String: Any] else {
                throw NSError(domain: "MFBPreflight", code: 1,
                    userInfo: [NSLocalizedDescriptionKey: "Invalid preflight report: missing overview estimates"])
            }
            try keys(estimates, ["conditional_copy_bytes", "largest_roundtrip_jpeg_bytes"])
        }
        if schema >= 6 {
            reportKeys.append("scratch_storage")
            if schema < 8 { reportKeys.append("launcher_minimum_free_bytes") }
            if let scratch = object["scratch_storage"] as? [String: Any] {
                try keys(scratch, ["status", "directory", "available_bytes", "diagnostic"])
            }
        }
        if schema >= 7 {
            reportKeys.append("host_memory")
            if let memory = object["host_memory"] as? [String: Any] {
                try keys(memory, ["available_bytes", "total_bytes"])
            }
        }
        try keys(object, reportKeys)
        let liveKey = schema >= 5 ? liveStemKey : stemKey
        for plan in plans {
            var planKeys = ["input", "output_requested", "in_place_requested", "files_discovered",
                "selected_images", "selected_videos", "filtered_media", "sidecars", "other_files",
                "selected_media_bytes", "entries", "relationships", "storage"]
            if schema >= 20 { planKeys.append("input_kind") }
            if plan.keys.contains("excluded_non_regular_count") { planKeys.append("excluded_non_regular_count") }
            for key in ["single_file_xmp", "single_file_aae"] where plan.keys.contains(key) {
                planKeys.append(key)
                guard let sidecar = plan[key] as? [String: Any] else {
                    try require(false, "single-file sidecar shape")
                    continue
                }
                try keys(sidecar, ["status", "candidate_relative_path"])
            }
            if schema >= 6 { planKeys.append("storage_scope") }
            if schema >= 8 {
                planKeys.append("disk_admission")
                guard let admission = plan["disk_admission"] as? [String: Any],
                    let status = admission["status"] as? String else {
                    try require(false, "volume admission shape")
                    continue
                }
                try require(["required", "unknown", "not_required"].contains(status), "volume admission status")
                try keys(admission, status == "required" ? ["status", "minimum_free_bytes"] : ["status"])
            }
            try keys(plan, planKeys)
            guard let storage = plan["storage"] as? [String: Any] else {
                try require(false, "storage observation shape")
                continue
            }
            try keys(storage, ["status", "directory", "available_bytes", "diagnostic"])
            guard let entries = plan["entries"] as? [[String: Any]],
                  let relationships = plan["relationships"] as? [[String: Any]] else {
                try require(false, "inventory shape")
                continue
            }
            for entry in entries {
                var expected = ["relative_path", "route", "selected", "bytes", "content_blake3", "action", "reason"]
                if schema >= 4 { expected.append("xmp_xml") }
                if schema >= 11 && entry.keys.contains("source_leaf_symlink") {
                    try require(entry["source_leaf_symlink"] as? Bool == true, "invalid symbolic-link observation")
                    expected.append("source_leaf_symlink")
                }
                if schema >= 16 && entry.keys.contains("suspected_wrapper_or_inspection_failed") {
                    try require(entry["suspected_wrapper_or_inspection_failed"] as? Bool == true, "invalid wrapper observation")
                    expected.append("suspected_wrapper_or_inspection_failed")
                }
                if schema >= 12, entry.keys.contains("img_fidelity") {
                    guard let evidence = entry["img_fidelity"] as? [String: Any] else {
                        throw NSError(domain: "MFBPreflight", code: 1,
                            userInfo: [NSLocalizedDescriptionKey: "Invalid IMG fidelity evidence"])
                    }
                    try keys(evidence, ["source_format", "source_semantics"])
                    expected.append("img_fidelity")
                }
                try keys(entry, expected)
            }
            for relationship in relationships {
                try keys(relationship, ["kind", "source_relative_path", "match_basis", "status",
                    "candidate_relative_paths", "candidate_count", "candidates_truncated", "verified"])
            }
        }
        for worker in workers {
            try keys(worker, ["name", "path", "status", "bytes", "executable_check"])
        }
        let snapshot = try JSONDecoder().decode(Self.self, from: data)
        let overview = schema == 10 || schema == 17
        try require(snapshot.schema_version == schema
            && snapshot.scope == (overview ? "launcher_routing_overview" : "launcher_routing_snapshot")
            && snapshot.read_only && !snapshot.execution_started, "read-only schema")
        try require(snapshot.plans.count == 1, "one selected input is required")
        let plan = snapshot.plans[0]
        if schema >= 20 {
            try require(["file", "directory"].contains(plan.input_kind ?? ""), "invalid input kind")
            if plan.input_kind == "file" {
                try require(plan.entries.count == 1 && pathKey(plan.entries[0].relative_path)
                    == pathKey((plan.input as NSString).lastPathComponent), "invalid single-file inventory")
            }
        }
        if let count = plan.excluded_non_regular_count {
            try require(count > 0 && (schema == 10 || schema >= 14), "invalid excluded special entry count")
        } else if schema == 14 {
            try require(false, "missing excluded special entry count")
        }
        try require((plan.single_file_aae != nil) == (schema == 18)
            && ((schema != 15 && schema != 18) || plan.single_file_xmp != nil), "missing single-file sidecar observation")
        for (ext, sidecar) in [("xmp", plan.single_file_xmp), ("aae", plan.single_file_aae)] {
            guard let sidecar else { continue }
            try require(!overview && schema >= 15 && plan.entries.count == 1
                && ["image", "video"].contains(plan.entries[0].route)
                && ["submit_img", "submit_vid"].contains(plan.entries[0].action)
                && ["candidate", "absent", "ambiguous", "unavailable"].contains(sidecar.status), "single-file sidecar observation")
            if let candidate = sidecar.candidate_relative_path {
                let input = plan.entries[0].relative_path
                let key = xmpFilenameKey(candidate, removingExtension: true)
                let matches = key == xmpFilenameKey(input, removingExtension: true)
                    || (ext == "xmp" && key == xmpFilenameKey(input, removingExtension: false))
                try require(sidecar.status == "candidate" && !candidate.isEmpty && candidate != "." && candidate != ".."
                    && !candidate.contains("/") && !candidate.contains("\0")
                    && pathKey(candidate) != pathKey(input)
                    && (candidate as NSString).pathExtension.lowercased() == ext && matches, "single-file sidecar candidate")
            } else {
                try require(sidecar.status != "candidate", "missing single-file sidecar candidate")
            }
        }
        try require(pathKey(plan.input) == pathKey(expectedInput) && plan.input.hasPrefix("/")
            && !plan.input.contains("\0"), "input identity")
        if let output = plan.output_requested {
            try require(output.hasPrefix("/") && !output.contains("\0"), "output path")
        }
        if let memory = snapshot.host_memory {
            try require(memory.total_bytes > 0 && memory.available_bytes <= memory.total_bytes
                && (plan.selected_images > 0 || plan.selected_videos > 0), "host memory observation")
        }
        try require(plan.storage.valid, "invalid storage evidence")
        if schema >= 6 {
            try require(!(plan.in_place_requested && plan.output_requested != nil), "conflicting output mode")
            let expectedScope = plan.output_requested == nil ? "input" : "output"
            try require(plan.storage_scope == expectedScope, "storage scope")
            let selected = plan.selected_images > 0 || plan.selected_videos > 0
            if schema >= 8 {
                try require(selected ? snapshot.scratch_storage?.valid == true : snapshot.scratch_storage == nil,
                    "scratch evidence")
                let admission = plan.disk_admission
                switch admission?.status {
                case "required":
                    let (minimum, overflow) = plan.selected_media_bytes.addingReportingOverflow(2_147_483_648)
                    try require(!overflow && admission?.minimum_free_bytes == minimum && plan.storage.status == "observed"
                        && (selected || expectedScope == "output"), "volume admission minimum")
                case "not_required":
                    try require(!selected, "missing volume admission")
                case "unknown":
                    // An inaccessible conditional copy target can leave the gate unknown even if its parent is readable.
                    try require(!selected || plan.storage.status == "unknown", "unexplained unknown volume admission")
                default:
                    try require(false, "volume admission")
                }
            } else if selected {
                let (minimum, overflow) = plan.selected_media_bytes.addingReportingOverflow(2_147_483_648)
                try require(!overflow && snapshot.launcher_minimum_free_bytes == minimum
                    && snapshot.scratch_storage?.valid == true, "resource admission evidence")
            } else {
                try require(snapshot.launcher_minimum_free_bytes == nil && snapshot.scratch_storage == nil,
                    "resource admission without selected media")
            }
        } else if plan.storage.status == "observed" {
            try require(plan.in_place_requested || plan.output_requested != nil, "storage destination is unbound")
        }
        if overview {
            try require(plan.entries.isEmpty && plan.relationships.isEmpty && plan.files_discovered > 0,
                "overview must omit all file details")
            if let estimates = snapshot.overview_estimates {
                if let bytes = estimates.largest_roundtrip_jpeg_bytes {
                    try require(plan.selected_images > 0 && bytes > 0 && bytes <= plan.selected_media_bytes,
                        "JPEG verification copy exceeds selected inventory")
                }
                if plan.in_place_requested || plan.other_files == 0 {
                    try require(estimates.conditional_copy_bytes == 0, "copy estimate without copy candidates")
                }
            }
            var total = 0
            for count in [plan.selected_images, plan.selected_videos, plan.filtered_media, plan.sidecars, plan.other_files] {
                let (next, overflow) = total.addingReportingOverflow(count)
                try require(count >= 0 && !overflow, "invalid routing count")
                total = next
            }
            try require(total == plan.files_discovered && (plan.selected_images > 0 || plan.selected_videos > 0
                || plan.selected_media_bytes == 0), "overview totals do not reconcile")
        } else {
            try require(plan.entries.count <= 2_000 && plan.files_discovered == plan.entries.count,
                "inventory exceeds 2,000 entries or is incomplete")
        }
        var byPath: [Data: PreflightEntry] = [:]
        var byStem: [Data: [PreflightEntry]] = [:]
        var liveByStem: [Data: [PreflightEntry]] = [:]
        var images = 0, videos = 0, filtered = 0, sidecars = 0, other = 0
        var selectedBytes: UInt64 = 0
        for entry in plan.entries {
            let key = pathKey(entry.relative_path)
            try require(validRelativePath(entry.relative_path) && byPath[key] == nil, "relative path identity")
            try require(entry.content_blake3.utf8.count == 64 && entry.content_blake3.utf8.allSatisfy {
                (48...57).contains($0) || (97...102).contains($0)
            }, "source content identity")
            byPath[key] = entry
            if schema >= 4 {
                try require((entry.xmp_xml != nil) == (entry.route == "sidecar"), "XMP content observation")
            }
            if entry.source_leaf_symlink != nil {
                try require(entry.source_leaf_symlink == true && ((entry.selected && ["image", "video"].contains(entry.route))
                    || (schema >= 20 && !entry.selected && entry.route == "copy_only")), "invalid link observation")
            }
            if entry.suspected_wrapper_or_inspection_failed != nil {
                try require(schema >= 16 && entry.suspected_wrapper_or_inspection_failed == true
                    && entry.source_leaf_symlink == nil
                    && ((entry.selected && ["image", "video"].contains(entry.route)) || entry.route == "copy_only"),
                    "invalid wrapper observation")
            }
            let action: String
            let reason: String
            switch entry.route {
            case "image", "video":
                byStem[stemKey(entry.relative_path), default: []].append(entry)
                liveByStem[liveKey(entry.relative_path), default: []].append(entry)
                if entry.selected {
                    if entry.route == "image" { images += 1 } else { videos += 1 }
                    let addition = selectedBytes.addingReportingOverflow(entry.bytes)
                    try require(!addition.overflow, "selected byte total overflow")
                    selectedBytes = addition.partialValue
                    if entry.suspected_wrapper_or_inspection_failed == true {
                        action = "retain"
                        reason = "suspected_wrapper_or_inspection_failed"
                    } else if entry.source_leaf_symlink == true {
                        action = "retain"
                        reason = "source_leaf_symlink"
                    } else {
                        action = entry.route == "image" ? "submit_img" : "submit_vid"
                        reason = entry.route == "image" ? "content_routed_to_image_worker" : "content_routed_to_video_worker"
                    }
                } else {
                    filtered += 1
                    action = "retain"
                    reason = "excluded_by_selected_media_filter"
                }
            case "sidecar":
                try require(!entry.selected, "sidecar selected as media")
                sidecars += 1
                action = "preserve_sidecar"
                reason = "metadata_sidecar_not_a_separate_media_task"
            case "copy_only":
                try require(!entry.selected, "other file selected as media")
                other += 1
                if entry.suspected_wrapper_or_inspection_failed == true {
                    action = "retain"
                    reason = "suspected_wrapper_or_inspection_failed"
                } else if entry.source_leaf_symlink == true {
                    action = "retain"
                    reason = "source_leaf_symlink"
                } else {
                    action = plan.in_place_requested ? "retain" : "copy_after_success"
                    reason = plan.in_place_requested ? "non_media_source_retained_in_place"
                        : "non_media_copy_is_conditional_on_successful_adjacent_processing"
                }
            default:
                try require(false, "unknown media route")
                continue
            }
            try require(entry.action == action && entry.reason == reason, "routing action")
            if let evidence = entry.img_fidelity {
                try require(action == "submit_img" && evidence.valid, "IMG format-level fidelity constraint")
            }
        }
        try require(overview || (images == plan.selected_images && videos == plan.selected_videos
            && filtered == plan.filtered_media && sidecars == plan.sidecars && other == plan.other_files
            && selectedBytes == plan.selected_media_bytes), "counts or bytes do not reconcile")
        var adjacentMedia: [Data: [PreflightEntry]] = [:]
        var sidecarKeys: [Data: Int] = [:]
        var aaeMedia: [Data: [PreflightEntry]] = [:]
        var aaeKeys: [Data: Int] = [:]
        if schema >= 9 {
            for entry in plan.entries where entry.route == "image" || entry.route == "video" {
                let name = xmpFilenameKey(entry.relative_path, removingExtension: false)
                let stem = xmpFilenameKey(entry.relative_path, removingExtension: true)
                aaeMedia[stem, default: []].append(entry)
                adjacentMedia[name, default: []].append(entry)
                if stem != name { adjacentMedia[stem, default: []].append(entry) }
            }
            for entry in plan.entries where entry.route == "sidecar" {
                try require(entry.relative_path.lowercased().hasSuffix(".xmp"), "invalid XMP sidecar name")
                sidecarKeys[xmpFilenameKey(entry.relative_path, removingExtension: true), default: 0] += 1
            }
            if schema >= 19 {
                for entry in plan.entries where entry.route == "copy_only" && (entry.relative_path as NSString).pathExtension.lowercased() == "aae" {
                    aaeKeys[xmpFilenameKey(entry.relative_path, removingExtension: true), default: 0] += 1
                }
            }
        }
        var observedSources = Set<Data>()
        for relationship in plan.relationships {
            let key = pathKey(relationship.source_relative_path)
            guard let source = byPath[key] else {
                try require(false, "relationship source is absent")
                continue
            }
            try require(observedSources.insert(key).inserted, "duplicate filename relationship")
            let candidates: [PreflightEntry]
            let ambiguous: Bool
            let basis: String
            switch relationship.kind {
            case "aae_filename":
                try require(schema >= 19 && source.route == "copy_only"
                    && (source.relative_path as NSString).pathExtension.lowercased() == "aae", "AAE relationship route")
                let stem = xmpFilenameKey(source.relative_path, removingExtension: true)
                candidates = aaeMedia[stem] ?? []
                ambiguous = candidates.count > 1 || (candidates.count == 1 && (aaeKeys[stem] ?? 0) > 1)
                basis = "adjacent_aae_name"
            case "xmp_filename":
                try require(source.route == "sidecar", "sidecar relationship route")
                if schema >= 9 {
                    candidates = adjacentMedia[xmpFilenameKey(source.relative_path, removingExtension: true)] ?? []
                    basis = "adjacent_xmp_name"
                    if candidates.count == 1, let candidate = candidates.first {
                        let name = xmpFilenameKey(candidate.relative_path, removingExtension: false)
                        let stem = xmpFilenameKey(candidate.relative_path, removingExtension: true)
                        ambiguous = (sidecarKeys[name] ?? 0) + (stem == name ? 0 : (sidecarKeys[stem] ?? 0)) > 1
                    } else {
                        ambiguous = candidates.count > 1
                    }
                } else {
                    let stem = stemKey(source.relative_path)
                    if let exact = byPath[stem], exact.route == "image" || exact.route == "video" {
                        candidates = [exact]
                        basis = "exact_filename"
                    } else {
                        candidates = byStem[stem] ?? []
                        basis = "same_directory_stem"
                    }
                    ambiguous = candidates.count > 1
                }
            case "live_photo_filename":
                try require(source.route == "image", "Live Photo filename source is not an image")
                let group = liveByStem[liveKey(source.relative_path)] ?? []
                candidates = group.filter { $0.route == "video" }
                try require(!candidates.isEmpty, "Live Photo filename candidate is absent")
                ambiguous = candidates.count > 1 || group.filter { $0.route == "image" }.count > 1
                basis = "same_directory_stem"
            default:
                try require(false, "unknown filename relationship")
                continue
            }
            let expectedPaths = candidates.prefix(64).map { pathKey($0.relative_path) }
            let status = candidates.isEmpty ? "unmatched" : (ambiguous ? "ambiguous" : "candidate")
            if relationship.match_basis == "apple_content_identifier" {
                try require(schema >= 5 && relationship.kind == "live_photo_filename" && status == "candidate"
                    && ["identifier_match", "identifier_mismatch", "identifier_unavailable"].contains(relationship.status)
                    && relationship.verified == (relationship.status == "identifier_match"), "invalid Live Photo identifier evidence")
            } else if relationship.match_basis == "xmp_document_id" {
                try require(schema >= 13 && relationship.kind == "xmp_filename" && status == "candidate"
                    && source.xmp_xml == .checked && candidates.first?.source_leaf_symlink != true
                    && ["document_id_text_match", "document_id_text_differ"].contains(relationship.status)
                    && !relationship.verified, "invalid XMP document ID observation")
            } else {
                try require(relationship.match_basis == basis && relationship.status == status
                    && !relationship.verified, "invalid filename relationship evidence")
            }
            try require(relationship.candidate_count == candidates.count
                && relationship.candidates_truncated == (candidates.count > 64)
                && relationship.candidate_relative_paths.map(pathKey) == expectedPaths, "filename candidates do not reconcile")
        }
        let expectedSources = Set(plan.entries.filter { entry in
            entry.route == "sidecar" || (schema >= 19 && entry.route == "copy_only"
                && plan.input_kind != "file" && (entry.relative_path as NSString).pathExtension.lowercased() == "aae") || (entry.route == "image"
                && (liveByStem[liveKey(entry.relative_path)] ?? []).contains { $0.route == "video" })
        }.map { pathKey($0.relative_path) })
        try require(observedSources == expectedSources, "filename observations are incomplete")
        let expectedWorkers = Set((plan.selected_images > 0 ? ["img"] : []) + (plan.selected_videos > 0 ? ["vid"] : []))
        try require(Set(snapshot.workers.map(\.name)) == expectedWorkers
            && snapshot.workers.count == expectedWorkers.count, "worker observations are incomplete")
        for worker in snapshot.workers {
            try require(worker.path.hasPrefix("/") && !worker.path.contains("\0")
                && ["available", "missing", "unreadable", "not_regular_file", "not_executable", "executable_unknown"].contains(worker.status)
                && ["unix_mode_bits", "unsupported_platform"].contains(worker.executable_check), "worker observation")
            if worker.status == "available" {
                try require(worker.bytes != nil && worker.executable_check == "unix_mode_bits", "available worker evidence")
            }
            if worker.status == "executable_unknown" {
                try require(worker.executable_check == "unsupported_platform", "unknown executable check")
            }
            if worker.status == "not_executable" {
                try require(worker.executable_check == "unix_mode_bits", "Unix executable check")
            }
        }
        return snapshot
    }
}

@MainActor
final class PreflightInspectorPanel: NSWindowController, NSTableViewDataSource, NSTableViewDelegate,
    NSSearchFieldDelegate, NSWindowDelegate {
    var onClose: (() -> Void)?
    private let language: String
    private let input = NSTextField(labelWithString: "")
    private let summary = NSTextField(wrappingLabelWithString: "")
    private let workers = NSTextField(wrappingLabelWithString: "")
    private let storage = NSTextField(labelWithString: "")
    private let search = NSSearchField()
    private let table = NSTableView()
    private let detail = NSTextView()
    private let status = NSTextField(labelWithString: "")
    private let progress = NSProgressIndicator()
    private var plan: PreflightPlan?
    private var rows: [PreflightEntry] = []

    private func text(_ english: String, _ chinese: String, _ japanese: String) -> String {
        if language == "zh-Hans" || language == "simplifiedChinese" { return chinese }
        if language == "ja" || language == "japanese" { return japanese }
        return english
    }

    init(language: String) {
        self.language = language
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 980, height: 640),
            styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
        super.init(window: window)
        window.minSize = NSSize(width: 760, height: 650)
        window.isReleasedWhenClosed = false
        window.delegate = self
        window.title = text("Routing Inspection", "处理预检", "処理前の確認")
        buildInterface()
    }

    required init?(coder: NSCoder) { nil }

    private func buildInterface() {
        let content = NSView()
        let stack = NSStackView()
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 8
        stack.translatesAutoresizingMaskIntoConstraints = false
        content.addSubview(stack)
        window?.contentView = content
        input.lineBreakMode = .byTruncatingMiddle
        input.font = .systemFont(ofSize: 13, weight: .semibold)
        summary.font = .systemFont(ofSize: 12)
        summary.maximumNumberOfLines = 4
        summary.lineBreakMode = .byTruncatingMiddle
        workers.font = .systemFont(ofSize: 12)
        workers.maximumNumberOfLines = 3
        workers.lineBreakMode = .byTruncatingMiddle
        storage.font = .systemFont(ofSize: 12)
        storage.isSelectable = true
        storage.lineBreakMode = .byTruncatingMiddle
        storage.maximumNumberOfLines = 5
        storage.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        search.placeholderString = text("Path, route, action or reason", "搜索路径、类型、动作或原因", "パス・種類・処理・理由を検索")
        search.setAccessibilityLabel(search.placeholderString)
        search.delegate = self
        table.delegate = self
        table.dataSource = self
        table.rowHeight = 24
        table.usesAlternatingRowBackgroundColors = true
        table.columnAutoresizingStyle = .lastColumnOnlyAutoresizingStyle
        for (identifier, title, width) in [
            ("path", text("File", "文件", "ファイル"), 290.0),
            ("route", text("Type", "类型", "種類"), 85.0),
            ("action", text("Action", "处理动作", "処理"), 155.0),
            ("reason", text("Reason", "原因", "理由"), 350.0)
        ] {
            let column = NSTableColumn(identifier: NSUserInterfaceItemIdentifier(identifier))
            column.title = title
            column.width = width
            column.minWidth = identifier == "path" ? 150 : 65
            table.addTableColumn(column)
        }
        table.setAccessibilityLabel(text("Read-only routing inventory", "只读处理清单", "読み取り専用の処理一覧"))
        let tableScroll = NSScrollView()
        tableScroll.documentView = table
        tableScroll.hasVerticalScroller = true
        tableScroll.hasHorizontalScroller = true
        tableScroll.borderType = .bezelBorder
        detail.isEditable = false
        detail.isSelectable = true
        detail.font = .systemFont(ofSize: 12)
        detail.textColor = .labelColor
        detail.backgroundColor = .textBackgroundColor
        detail.textContainerInset = NSSize(width: 8, height: 6)
        detail.isVerticallyResizable = true
        detail.isHorizontallyResizable = false
        detail.textContainer?.widthTracksTextView = true
        detail.autoresizingMask = [.width]
        detail.setAccessibilityLabel(text("File and metadata details", "文件与元数据详情", "ファイルとメタデータの詳細"))
        let detailScroll = NSScrollView()
        detailScroll.documentView = detail
        detailScroll.hasVerticalScroller = true
        detailScroll.borderType = .bezelBorder
        progress.style = .spinning
        progress.controlSize = .small
        progress.isDisplayedWhenStopped = false
        let footer = NSStackView(views: [progress, status])
        footer.spacing = 8
        status.font = .systemFont(ofSize: 11)
        status.textColor = .secondaryLabelColor
        status.lineBreakMode = .byTruncatingTail
        for view in [input, summary, workers, storage, search, tableScroll, detailScroll, footer] {
            stack.addArrangedSubview(view)
            view.widthAnchor.constraint(equalTo: stack.widthAnchor).isActive = true
        }
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: content.leadingAnchor, constant: 16),
            stack.trailingAnchor.constraint(equalTo: content.trailingAnchor, constant: -16),
            stack.topAnchor.constraint(equalTo: content.topAnchor, constant: 12),
            stack.bottomAnchor.constraint(equalTo: content.bottomAnchor, constant: -12),
            tableScroll.heightAnchor.constraint(greaterThanOrEqualToConstant: 180),
            detailScroll.heightAnchor.constraint(equalToConstant: 110),
            progress.widthAnchor.constraint(equalToConstant: 16),
            progress.heightAnchor.constraint(equalToConstant: 16)
        ])
        tableScroll.setContentHuggingPriority(.defaultLow, for: .vertical)
    }

    func showLoading(input: String) {
        plan = nil
        rows = []
        table.deselectAll(nil)
        table.reloadData()
        self.input.stringValue = input
        self.input.toolTip = input
        self.input.setAccessibilityLabel(input)
        summary.stringValue = text("Reading selected input…", "正在检查选定路径…", "選択したパスを確認中…")
        workers.stringValue = ""
        storage.stringValue = ""
        storage.toolTip = nil
        storage.setAccessibilityLabel(nil)
        detail.string = ""
        search.stringValue = ""
        search.isEnabled = false
        status.stringValue = text("Read-only inspection · Processing has not started", "只读预检 · 尚未开始处理", "読み取り専用の確認 · 処理は未開始")
        progress.startAnimation(nil)
        showWindow(nil)
        window?.makeKeyAndOrderFront(nil)
    }

    func showReport(data: Data, expectedInput: String) throws {
        try loadReport(data: data, expectedInput: expectedInput)
        showWindow(nil)
        window?.makeKeyAndOrderFront(nil)
    }

    private func loadReport(data: Data, expectedInput: String) throws {
        let snapshot = try PreflightSnapshot.decode(data, expectedInput: expectedInput)
        let plan = snapshot.plans[0]
        self.plan = plan
        progress.stopAnimation(nil)
        input.stringValue = plan.input
        input.toolTip = plan.input
        input.setAccessibilityLabel(plan.input)
        let output: String
        if plan.in_place_requested {
            output = text("In place", "原位处理", "元の場所で処理")
        } else if let path = plan.output_requested {
            output = text("Local output", "本地输出", "ローカル出力") + ": " + Self.displayPath(path)
        } else {
            output = text("Output not specified", "未指定输出", "出力先は未指定")
        }
        summary.stringValue = text("Files", "文件", "ファイル") + ": \(plan.files_discovered)  · IMG: \(plan.selected_images)  · VID: \(plan.selected_videos)  · "
            + text("Filtered", "未选中媒体", "対象外メディア") + ": \(plan.filtered_media)  · XMP: \(plan.sidecars)  · "
            + text("Other", "其他文件", "その他") + ": \(plan.other_files)  · "
            + text("Selected bytes", "选中媒体字节", "対象メディアのバイト") + ": \(plan.selected_media_bytes)\n\(output)  · "
            + text("No Photos import", "不导入照片图库", "写真ライブラリに読み込まない")
        if let count = plan.excluded_non_regular_count {
            summary.stringValue += "\n" + text("Excluded special entries (not opened or processed)", "已排除特殊条目（未打开或处理）", "除外された特殊項目（開かず処理しません）") + ": \(count)"
        }
        summary.toolTip = summary.stringValue
        summary.setAccessibilityLabel(summary.stringValue)
        workers.stringValue = snapshot.workers.map { worker in
            "\(worker.name.uppercased()): \(workerText(worker.status))  · \(worker.path)"
        }.joined(separator: "\n")
        workers.toolTip = workers.stringValue
        workers.setAccessibilityLabel(workers.stringValue)
        workers.isHidden = snapshot.workers.isEmpty
        displayStorage(plan.storage, scope: plan.storage_scope,
            minimum: plan.disk_admission?.minimum_free_bytes ?? snapshot.launcher_minimum_free_bytes,
            gateStatus: plan.disk_admission?.status, scratch: snapshot.scratch_storage,
            memory: snapshot.host_memory, showMemory: snapshot.schema_version >= 7 && (plan.selected_images > 0 || plan.selected_videos > 0),
            copyBytes: snapshot.isOverview ? snapshot.overview_estimates?.conditional_copy_bytes : plan.conditionalCopyBytes,
            showCopyEstimate: !plan.in_place_requested,
            roundtripBytes: snapshot.isOverview ? snapshot.overview_estimates?.largest_roundtrip_jpeg_bytes : plan.largestRoundtripJPEGBytes)
        search.isEnabled = !snapshot.isOverview
        applyFilter()
    }

    private func displayStorage(_ observation: PreflightStorage, scope: String?, minimum: UInt64?,
                                gateStatus: String?, scratch: PreflightStorage?, memory: PreflightHostMemory?, showMemory: Bool,
                                copyBytes: UInt64?, showCopyEstimate: Bool, roundtripBytes: UInt64?) {
        func capacity(_ observation: PreflightStorage) -> String {
            guard let available = observation.available_bytes else {
                return text("unknown", "未知", "不明")
            }
            return readableBytes(available)
        }
        func readableBytes(_ count: UInt64) -> String {
            Int64(exactly: count).map { ByteCountFormatter.string(fromByteCount: $0, countStyle: .file) }
                ?? String(count) + " bytes"
        }
        func detail(_ observation: PreflightStorage) -> String {
            if let location = observation.directory, let available = observation.available_bytes {
                return Self.displayPath(location) + "\n" + String(available) + " bytes"
            }
            if observation.diagnostic == "destination_not_bound" {
                return text("No destination bound", "尚未绑定输出目标", "出力先は未確定")
            }
            return observation.diagnostic ?? ""
        }
        let limits = text("Available space is measured at inspection. Total output and peak scratch usage depend on encoding. This local operation writes no Photos assets.",
            "可用容量取自本次预检。输出总量和临时空间峰值取决于实际编码。本次本地处理无需写入照片图库。",
            "空き容量は確認時点の値です。出力総量と一時領域のピークはエンコード時に決まります。このローカル処理は写真ライブラリに書き込みません。")
        let target = scope == "input" ? text("Input filesystem available", "输入所在文件系统可用", "入力側の空き容量")
            : text("Output filesystem available", "输出所在文件系统可用", "出力先の空き容量")
        var lines = [target + " · " + capacity(observation)]
        var details = [detail(observation)]
        if let minimum {
            let outcome: String
            if let available = observation.available_bytes {
                outcome = available >= minimum
                    ? text("meets launcher minimum", "达到启动最低要求", "起動時の最低条件を満たす")
                    : text("below launcher minimum", "低于启动最低要求", "起動時の最低条件を下回る")
            } else {
                outcome = text("comparison unavailable", "无法比较", "比較できません")
            }
            lines[0] += " · " + outcome + " (" + readableBytes(minimum) + ")"
            details.append(text("Launcher minimum: selected media bytes + 2 GiB; a policy threshold, not a forecast", "启动最低要求：选中媒体字节 + 2 GiB；这是策略门槛，不是实际需求预测", "起動条件：対象メディアのバイト数 + 2 GiB。予測値ではなくポリシー上の閾値です") + " · " + String(minimum) + " bytes")
        }
        if gateStatus == "unknown" {
            lines.append(text("Destination volume minimum is unknown", "目标卷的启动门槛未知", "出力先ボリュームの起動条件は不明です"))
        }
        if gateStatus == "not_required" {
            lines.append(text("No destination write planned", "此输入无需写入目标卷", "この入力は出力先への書き込み予定なし"))
        }
        if let scratch {
            lines.append(text("Scratch filesystem available", "临时目录所在文件系统可用", "作業領域の空き容量")
                + " · " + capacity(scratch))
            details.append(detail(scratch))
        }
        if let roundtripBytes {
            lines.append(text("Largest JPEG verification copy / source read buffer", "最大 JPEG 核验副本／源文件读取缓冲区", "最大 JPEG 検証コピー／元ファイル読み込みバッファ") + " · " + readableBytes(roundtripBytes))
            details.append(text("If every identified JPEG takes the reversible JXL route, its reconstructed copy has exactly the source length. This shows the largest such file. Concurrent copies and encoder candidates also use space.",
                "已识别的 JPEG 若走可逆 JXL 路径，每份回解副本与源 JPEG 字节数相同。此处取其中最大值；并行回解和候选编码还会占用额外空间。",
                "識別済みの JPEG がすべて可逆 JXL 経路を使う場合、復元コピーは元の JPEG と同じバイト数です。ここでは最大の1件を示します。並列処理とエンコード候補にも容量が必要です。"))
            details.append(text("On the reversible JPEG-to-JXL path, reading one source into memory requires at least its scanned byte size. This is conditional on that path being used, not total or peak memory; skips, concurrency, decoding and encoding can change actual usage.",
                "若使用可逆 JPEG 转 JXL 路径，读取单个源文件需要至少与扫描时文件大小相同的缓冲区。仅在使用该路径时适用，不是总内存或峰值；跳过、并行、解码和编码会影响实际用量。",
                "可逆 JPEG から JXL への経路では、元ファイル1件の読み込みにスキャン時のファイルサイズ以上のバッファが必要です。この経路を使う場合の値であり、総メモリやピークではありません。スキップ、並列処理、デコード、エンコードにより実際の使用量は変わります。"))
        }
        if showCopyEstimate {
            lines.append(text("Conditional non-media copies", "条件复制的非媒体文件", "条件付きの非メディアコピー")
                + " · " + (copyBytes.map(readableBytes) ?? text("unknown", "未知", "不明")))
            details.append(text("Sum of scanned copy candidates if all are copied unchanged. Existing files may be skipped; media, XMP, filesystem overhead and other output are excluded. This is not total or reserved space.",
                "扫描到的复制候选按原大小全部复制时的字节总和。已有文件可能跳过；不含媒体、XMP、文件系统开销和其他输出，并非总需求或预留空间。",
                "検出されたコピー候補をすべて変更せずコピーした場合の合計です。既存ファイルはスキップされる場合があります。メディア、XMP、ファイルシステムの追加領域やその他の出力は含まず、必要総容量や予約容量ではありません。"))
        }
        if showMemory {
            let available = memory.map { readableBytes($0.available_bytes) + " / " + readableBytes($0.total_bytes) }
                ?? text("unknown", "未知", "不明")
            lines.append(text("System memory available / total", "系统内存可用量／总量", "システムメモリの空き／合計") + " · " + available)
            details.append(text("Encoder peak memory is unknown.", "编码器峰值内存需求未知。", "エンコーダのピークメモリ使用量は不明です。"))
        }
        storage.stringValue = lines.joined(separator: "\n")
        storage.toolTip = (details + [limits]).joined(separator: "\n")
        storage.setAccessibilityLabel(storage.stringValue + "\n" + (storage.toolTip ?? ""))
    }

    func showError(_ message: String) {
        progress.stopAnimation(nil)
        plan = nil
        rows = []
        table.deselectAll(nil)
        table.reloadData()
        search.isEnabled = false
        summary.stringValue = text("Inspection unavailable", "预检不可用", "確認できません")
        workers.stringValue = ""
        storage.stringValue = ""
        storage.toolTip = nil
        storage.setAccessibilityLabel(nil)
        status.stringValue = text("No validated report · Processing has not started", "未获得有效报告 · 尚未开始处理", "有効なレポートなし · 処理は未開始")
        detail.string = message
    }

    private func workerText(_ value: String) -> String {
        switch value {
        case "available": return text("Readable file, execute bits set", "文件可读，执行位已设置", "読み取り可能・実行ビットあり")
        case "missing": return text("File missing", "文件不存在", "ファイルなし")
        case "unreadable": return text("File unreadable", "无法读取文件", "読み取り不可")
        case "not_regular_file": return text("Not a regular file", "不是普通文件", "通常ファイルではありません")
        case "not_executable": return text("Executable permission absent", "没有执行权限", "実行権限なし")
        default: return text("Executable permission unknown", "执行权限未知", "実行権限は不明")
        }
    }

    private func routeText(_ value: String) -> String {
        switch value {
        case "image": return text("Image", "图像", "画像")
        case "video": return text("Video", "视频", "動画")
        case "sidecar": return "XMP"
        default: return text("Other", "其他", "その他")
        }
    }

    private func actionText(_ value: String) -> String {
        switch value {
        case "submit_img": return text("Submit to IMG", "交给 IMG", "IMG に渡す")
        case "submit_vid": return text("Submit to VID", "交给 VID", "VID に渡す")
        case "preserve_sidecar": return text("Preserve sidecar", "保留附属元数据", "付属メタデータを保持")
        case "copy_after_success": return text("Copy after success", "成功后复制", "成功後にコピー")
        default: return text("Retain source", "保留源文件", "元ファイルを保持")
        }
    }

    private func reasonText(_ value: String) -> String {
        switch value {
        case "content_routed_to_image_worker": return text("Image content identified", "内容识别为图像", "内容を画像と識別")
        case "suspected_wrapper_or_inspection_failed": return text("Possible wrapped file or inspection failure; retained for review", "疑似包装文件或无法检查，已保留待核对", "包装ファイルの可能性または検査失敗のため確認用に保持")
        case "source_leaf_symlink": return text("Source is a symbolic link; it is retained", "源文件是符号链接，原位保留", "元ファイルはシンボリックリンクのためそのまま保持")
        case "content_routed_to_video_worker": return text("Video content identified", "内容识别为视频", "内容を動画と識別")
        case "excluded_by_selected_media_filter": return text("Outside selected media filter", "不在选定媒体范围内", "選択したメディア範囲の対象外")
        case "metadata_sidecar_not_a_separate_media_task": return text("Metadata, not a separate media task", "附属元数据，不单独转码", "付属メタデータ・単独の変換対象ではありません")
        case "non_media_source_retained_in_place": return text("Other file retained in place", "其他文件原位保留", "その他のファイルを元の場所に保持")
        default: return text("Copy only after successful adjacent processing", "相邻处理成功后才复制", "隣接処理の成功後にのみコピー")
        }
    }

    func controlTextDidChange(_ notification: Notification) { applyFilter() }

    private func applyFilter() {
        let query = search.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
        rows = (plan?.entries ?? []).filter { entry in
            query.isEmpty || [entry.relative_path, entry.route, routeText(entry.route), entry.action,
                actionText(entry.action), entry.reason, reasonText(entry.reason)]
                .contains { $0.localizedCaseInsensitiveContains(query) }
        }
        table.deselectAll(nil)
        table.reloadData()
        detail.string = ""
        if let plan, plan.entries.isEmpty && plan.files_discovered > 0 {
            status.stringValue = text("Summary only · All files counted", "仅显示概览 · 已统计全部文件", "概要のみ · 全ファイルを集計済み")
            detail.string = text("File details exceed the display limit. Select an individual file or a smaller folder to inspect its details.",
                "逐文件明细超过显示上限。选择单个文件或较小的子目录可查看明细。",
                "ファイルの詳細が表示上限を超えています。個別のファイルまたは小さいフォルダを選択して詳細を確認してください。")
        } else {
            status.stringValue = text("Showing", "显示", "表示") + " \(rows.count) / \(plan?.entries.count ?? 0)  · "
                + text("Routing snapshot only · No encoding or delivery proof", "仅为路由快照 · 不是编码或交付证明", "経路のスナップショットのみ · エンコード・引き渡しの証明ではありません")
        }
    }

    func numberOfRows(in tableView: NSTableView) -> Int { rows.count }

    private static func displayPath(_ path: String) -> String {
        path.replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\n", with: "\\n")
            .replacingOccurrences(of: "\r", with: "\\r")
            .replacingOccurrences(of: "\t", with: "\\t")
    }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        guard rows.indices.contains(row), let column = tableColumn else { return nil }
        let entry = rows[row]
        let value: String
        switch column.identifier.rawValue {
        case "path": value = Self.displayPath(entry.relative_path)
        case "route": value = routeText(entry.route)
        case "action": value = actionText(entry.action)
        default: value = reasonText(entry.reason)
        }
        let cell = tableView.makeView(withIdentifier: column.identifier, owner: nil) as? NSTableCellView
            ?? NSTableCellView()
        cell.identifier = column.identifier
        let label: NSTextField
        if let existing = cell.textField {
            label = existing
        } else {
            label = NSTextField(labelWithString: "")
            label.translatesAutoresizingMaskIntoConstraints = false
            cell.addSubview(label)
            cell.textField = label
            NSLayoutConstraint.activate([
                label.leadingAnchor.constraint(equalTo: cell.leadingAnchor, constant: 4),
                label.trailingAnchor.constraint(equalTo: cell.trailingAnchor, constant: -4),
                label.centerYAnchor.constraint(equalTo: cell.centerYAnchor)
            ])
        }
        label.stringValue = value
        label.font = .systemFont(ofSize: 12)
        label.usesSingleLineMode = true
        label.lineBreakMode = .byTruncatingTail
        label.toolTip = value
        label.setAccessibilityLabel(value)
        return cell
    }

    func tableViewSelectionDidChange(_ notification: Notification) {
        guard rows.indices.contains(table.selectedRow), let plan else { detail.string = ""; return }
        let entry = rows[table.selectedRow]
        let key = Data(entry.relative_path.utf8)
        let relationships = plan.relationships.filter {
            Data($0.source_relative_path.utf8) == key || ($0.match_basis == "apple_content_identifier"
                && $0.candidate_relative_paths.contains { Data($0.utf8) == key })
                || (["adjacent_xmp_name", "xmp_document_id"].contains($0.match_basis) && (entry.route == "image" || entry.route == "video")
                    && [xmpFilenameKey(entry.relative_path, removingExtension: false),
                        xmpFilenameKey(entry.relative_path, removingExtension: true)]
                        .contains(xmpFilenameKey($0.source_relative_path, removingExtension: true)))
                || ($0.kind == "aae_filename" && (entry.route == "image" || entry.route == "video")
                    && xmpFilenameKey(entry.relative_path, removingExtension: true) == xmpFilenameKey($0.source_relative_path, removingExtension: true))
        }
        var lines = [Self.displayPath(entry.relative_path), "\(routeText(entry.route))  · \(actionText(entry.action))  · \(entry.bytes) "
            + text("bytes", "字节", "バイト"), reasonText(entry.reason)]
        if let evidence = entry.img_fidelity { lines.append(evidence.description) }
        for (name, sidecar) in [("XMP", plan.single_file_xmp), ("AAE", plan.single_file_aae)] {
            guard let sidecar else { continue }
            let status: String
            switch sidecar.status {
            case "candidate": status = text("Filename candidate; ownership is unverified", "文件名候选；归属未验证", "ファイル名の候補・関連は未確認")
            case "absent": status = text("No adjacent candidate observed", "未发现相邻候选", "隣接する候補なし")
            case "ambiguous": status = text("Multiple candidates; needs review", "有多个候选，需要核对", "候補が複数あります")
            default: status = text("Could not check adjacent files", "无法核对相邻文件", "隣接ファイルを確認できません")
            }
            lines.append(name + ": " + status)
            if let path = sidecar.candidate_relative_path { lines.append(Self.displayPath(path)) }
        }
        lines.append(text("Scanned content fingerprint", "扫描时的内容指纹", "スキャン時の内容指紋") + " (BLAKE3):")
        lines.append(entry.content_blake3)
        lines.append(text("Records the bytes read during this scan; final media verification is still required.",
            "标识本次扫描读到的文件内容；处理结果仍需完整验证。",
            "今回のスキャンで読み取った内容を識別します。処理結果の検証は別途必要です。"))
        if entry.route == "sidecar" {
            lines.append(xmpXmlText(entry.xmp_xml))
        }
        for relationship in relationships {
            let kind = relationship.kind == "xmp_filename" ? "XMP" : (relationship.kind == "aae_filename" ? "AAE" : "Live Photo")
            lines.append("\(kind): \(relationshipText(relationship.status))")
            let reverse = ["xmp_filename", "aae_filename"].contains(relationship.kind) && (entry.route == "image" || entry.route == "video")
            let relatedPaths = reverse || entry.route == "video" ? [relationship.source_relative_path] : relationship.candidate_relative_paths
            lines += relatedPaths.map(Self.displayPath)
            if relationship.candidates_truncated && !reverse {
                lines.append(text("Showing 64 of \(relationship.candidate_count) candidates",
                    "共 \(relationship.candidate_count) 个候选，显示前 64 个",
                    "候補 \(relationship.candidate_count) 件のうち64件を表示"))
            }
        }
        detail.string = lines.joined(separator: "\n")
    }

    private func relationshipText(_ status: String) -> String {
        switch status {
        case "document_id_text_match":
            return text("Document ID tags match. Ownership remains unverified.", "文档标识相同，归属待核验。", "文書識別子は一致。関連付けは未確認です。")
        case "document_id_text_differ":
            return text("Document ID tags differ. Ownership remains unverified.", "文档标识不同，归属待核验。", "文書識別子は異なります。関連付けは未確認です。")
        case "identifier_match":
            return text("Apple content identifiers match", "Apple 内容标识一致", "Appleのコンテンツ識別子が一致")
        case "identifier_mismatch":
            return text("Apple content identifiers differ", "Apple 内容标识不同", "Appleのコンテンツ識別子が不一致")
        case "identifier_unavailable":
            return text("Apple content identifiers could not be verified", "未能核验 Apple 内容标识", "Appleのコンテンツ識別子を確認できませんでした")
        case "unmatched":
            return text("No filename candidate", "未找到同名候选", "ファイル名が一致する候補なし")
        case "ambiguous":
            return text("Multiple filename candidates, unverified", "有多个同名候选，待核验", "ファイル名が一致する候補が複数・未検証")
        default:
            return text("Filename candidate, unverified", "有同名候选，待核验", "ファイル名が一致する候補・未検証")
        }
    }

    private func xmpXmlText(_ result: PreflightXmpXml?) -> String {
        switch result {
        case .checked:
            return text("XMP XML structure verified", "XMP 的 XML 结构已核验", "XMPのXML構造を確認済み")
        case .rejected:
            return text("XMP XML is malformed or uses a prohibited declaration",
                "XMP 的 XML 格式有误或包含禁用的声明", "XMPのXML形式が不正か、禁止された宣言があります")
        case .unavailable, nil:
            return text("XMP XML structure could not be verified", "未能核验 XMP 的 XML 结构", "XMPのXML構造を確認できませんでした")
        }
    }

    func windowWillClose(_ notification: Notification) {
        let callback = onClose
        onClose = nil
        callback?()
    }

    private static func fixture(directory: String = "") -> [String: Any] {
        let media = directory + "\u{56fe}\u{50cf}\n\""
        func entry(_ path: String, _ route: String, _ action: String, _ reason: String) -> [String: Any] {
            ["relative_path": path, "route": route, "selected": route != "sidecar", "bytes": 4,
                "content_blake3": String(repeating: "a", count: 64),
                "xmp_xml": route == "sidecar" ? ("checked" as Any) : NSNull(),
                "action": action, "reason": reason]
        }
        return ["schema_version": 4, "scope": "launcher_routing_snapshot", "read_only": true,
            "execution_started": false, "plans": [["input": "/synthetic/preflight", "output_requested": NSNull(),
                "in_place_requested": false, "files_discovered": 3, "selected_images": 1, "selected_videos": 1,
                "filtered_media": 0, "sidecars": 1, "other_files": 0, "selected_media_bytes": 8,
                "storage": ["status": "unknown", "directory": NSNull(), "available_bytes": NSNull(),
                    "diagnostic": "destination_not_bound"],
                "entries": [entry(media + ".jpg", "image", "submit_img", "content_routed_to_image_worker"),
                    entry(media + ".mov", "video", "submit_vid", "content_routed_to_video_worker"),
                    entry(media + ".jpg.xmp", "sidecar", "preserve_sidecar", "metadata_sidecar_not_a_separate_media_task")],
                "relationships": [["kind": "live_photo_filename", "source_relative_path": media + ".jpg",
                    "match_basis": "same_directory_stem", "status": "candidate",
                    "candidate_relative_paths": [media + ".mov"], "candidate_count": 1,
                    "candidates_truncated": false, "verified": false],
                    ["kind": "xmp_filename", "source_relative_path": media + ".jpg.xmp", "match_basis": "exact_filename",
                        "status": "candidate", "candidate_relative_paths": [media + ".jpg"], "candidate_count": 1,
                        "candidates_truncated": false, "verified": false]]]],
            "workers": ["img", "vid"].map { name in
                ["name": name, "path": "/synthetic/bin/\(name)", "status": "available", "bytes": 4,
                    "executable_check": "unix_mode_bits"] as [String: Any]
            }]
    }

    static func selfTest() -> [String] {
        var failures: [String] = []
        if displayPath("a\n\t\\n.jpg") != "a\\n\\t\\\\n.jpg" {
            failures.append("filename control characters were hidden or confused with literal escapes")
        }
        func check(_ name: String, _ object: [String: Any], accepted: Bool = false) {
            do {
                let data = try JSONSerialization.data(withJSONObject: object)
                _ = try PreflightSnapshot.decode(data, expectedInput: "/synthetic/preflight")
                if !accepted { failures.append("invalid preflight accepted: \(name)") }
            } catch {
                if accepted { failures.append("valid preflight rejected: \(name): \(error.localizedDescription)") }
            }
        }
        let original = fixture()
        check("synthetic routing", original, accepted: true)
        guard let plans = original["plans"] as? [[String: Any]], var plan = plans.first,
              let entries = plan["entries"] as? [[String: Any]],
              let relationships = plan["relationships"] as? [[String: Any]] else {
            return failures + ["invalid preflight test fixture"]
        }
        do {
            var outputPlan = plan
            outputPlan["output_requested"] = "/synthetic/elsewhere/output"
            var report = original
            report["plans"] = [outputPlan]
            let data = try JSONSerialization.data(withJSONObject: report)
            for (language, label, photos) in [("en", "Local output", "No Photos import"),
                ("zh-Hans", "本地输出", "不导入照片图库"), ("ja", "ローカル出力", "写真ライブラリに読み込まない")] {
                let panel = PreflightInspectorPanel(language: language)
                try panel.loadReport(data: data, expectedInput: "/synthetic/preflight")
                let rendered = panel.summary.stringValue
                if !rendered.contains(label) || !rendered.contains("/synthetic/elsewhere/output") || !rendered.contains(photos) {
                    failures.append("explicit local output missing in \(language): \(rendered)")
                }
            }
        } catch { failures.append("explicit local output fixture failed: \(error.localizedDescription)") }
        do {
            var copy = entries[0]
            copy["relative_path"] = "notes.txt"
            copy["route"] = "copy_only"
            copy["selected"] = false
            copy["bytes"] = 123
            copy["xmp_xml"] = NSNull()
            copy["action"] = "copy_after_success"
            copy["reason"] = "non_media_copy_is_conditional_on_successful_adjacent_processing"
            var copyPlan = plan
            copyPlan["files_discovered"] = 4
            copyPlan["other_files"] = 1
            copyPlan["entries"] = entries + [copy]
            var report = original
            report["plans"] = [copyPlan]
            let data = try JSONSerialization.data(withJSONObject: report)
            let decoded = try PreflightSnapshot.decode(data, expectedInput: "/synthetic/preflight")
            let panel = PreflightInspectorPanel(language: "en")
            try panel.loadReport(data: data, expectedInput: "/synthetic/preflight")
            if decoded.plans[0].conditionalCopyBytes != 123 { failures.append("conditional copy sum incorrect") }
            if !panel.storage.stringValue.contains("123") { failures.append("conditional copy value missing: \(panel.storage.stringValue)") }
            if !(panel.storage.toolTip ?? "").contains("not total or reserved space") {
                failures.append("conditional copy estimate limits omitted: \(panel.storage.toolTip ?? "nil")")
            }
            let firstCopy = copy
            copy["bytes"] = UInt64.max
            copy["relative_path"] = "second.txt"
            copyPlan["files_discovered"] = 5
            copyPlan["other_files"] = 2
            copyPlan["entries"] = entries + [firstCopy, copy]
            report["plans"] = [copyPlan]
            let overflow = try PreflightSnapshot.decode(JSONSerialization.data(withJSONObject: report), expectedInput: "/synthetic/preflight")
            if overflow.plans[0].conditionalCopyBytes != nil { failures.append("copy estimate overflow was not unknown") }
        } catch { failures.append("conditional copy estimate fixture failed: \(error.localizedDescription)") }
        let xmpLabels = [
            ("en", ["XMP XML structure verified", "XMP XML is malformed or uses a prohibited declaration",
                "XMP XML structure could not be verified"]),
            ("zh-Hans", ["XMP 的 XML 结构已核验", "XMP 的 XML 格式有误或包含禁用的声明", "未能核验 XMP 的 XML 结构"]),
            ("ja", ["XMPのXML構造を確認済み", "XMPのXML形式が不正か、禁止された宣言があります",
                "XMPのXML構造を確認できませんでした"])
        ]
        for (language, expected) in xmpLabels {
            let panel = PreflightInspectorPanel(language: language)
            let actual = [panel.xmpXmlText(.checked), panel.xmpXmlText(.rejected), panel.xmpXmlText(.unavailable)]
            if actual != expected || panel.xmpXmlText(nil) != expected[2] || panel.detail.accessibilityLabel()?.isEmpty != false {
                failures.append("XMP XML status or accessibility label missing in " + language)
            }
        }
        var olderReport = original
        olderReport["schema_version"] = 3
        var olderPlan = plan
        olderPlan["entries"] = entries.map { entry in
            var olderEntry = entry
            olderEntry.removeValue(forKey: "xmp_xml")
            return olderEntry
        }
        olderReport["plans"] = [olderPlan]
        check("older routing with no XMP XML observation", olderReport, accepted: true)
        for result in ["identifier_match", "identifier_mismatch", "identifier_unavailable"] {
            var observed = relationships
            observed[0]["match_basis"] = "apple_content_identifier"
            observed[0]["status"] = result
            let matched = result == "identifier_match"
            observed[0]["verified"] = matched
            var observedPlan = plan
            observedPlan["relationships"] = observed
            var identified = original
            identified["plans"] = [observedPlan]
            check("identifier evidence on older schema", identified)
            identified["schema_version"] = 5
            check("Live Photo identifier evidence: " + result, identified, accepted: true)
            observed[0]["verified"] = !matched
            observedPlan["relationships"] = observed
            identified["plans"] = [observedPlan]
            check("inconsistent Live Photo identifier verification: " + result, identified)
        }
        var xmpIdentity = relationships
        xmpIdentity[1]["match_basis"] = "apple_content_identifier"
        xmpIdentity[1]["status"] = "identifier_match"
        xmpIdentity[1]["verified"] = true
        var xmpIdentityPlan = plan
        xmpIdentityPlan["relationships"] = xmpIdentity
        var xmpIdentityReport = original
        xmpIdentityReport["schema_version"] = 5
        xmpIdentityReport["plans"] = [xmpIdentityPlan]
        check("XMP relationship claimed Live Photo identity", xmpIdentityReport)
        for value in ["rejected", "unavailable"] {
            var changed = entries
            changed[2]["xmp_xml"] = value
            var changedPlan = plan
            changedPlan["entries"] = changed
            var report = original
            report["plans"] = [changedPlan]
            check("XMP XML observation: " + value, report, accepted: true)
        }
        for (index, value) in [(0, "checked" as Any), (2, NSNull()), (2, "unknown"), (2, true)] {
            var changed = entries
            changed[index]["xmp_xml"] = value
            var changedPlan = plan
            changedPlan["entries"] = changed
            var report = original
            report["plans"] = [changedPlan]
            check("invalid XMP XML observation", report)
        }
        for fingerprint in [NSNull(), "", String(repeating: "a", count: 63),
            String(repeating: "g", count: 64), String(repeating: "A", count: 64), 123, true] as [Any] {
            var invalidEntries = entries
            invalidEntries[0]["content_blake3"] = fingerprint
            var invalidPlan = plan
            invalidPlan["entries"] = invalidEntries
            var invalidReport = original
            invalidReport["plans"] = [invalidPlan]
            check("invalid content fingerprint", invalidReport)
        }
        var absentStorage = plan
        absentStorage.removeValue(forKey: "storage")
        var absentReport = original
        absentReport["plans"] = [absentStorage]
        check("missing storage observation", absentReport)
        let observed: [String: Any] = ["status": "observed", "directory": "/synthetic",
            "available_bytes": UInt64(0), "diagnostic": NSNull()]
        var capacityPlan = plan
        capacityPlan["output_requested"] = "/synthetic/output"
        capacityPlan["storage"] = observed
        var capacityReport = original
        capacityReport["plans"] = [capacityPlan]
        check("observed zero capacity", capacityReport, accepted: true)
        var resourcePlan = capacityPlan
        resourcePlan["storage_scope"] = "output"
        var resources = capacityReport
        resources["schema_version"] = 6
        resources["plans"] = [resourcePlan]
        resources["launcher_minimum_free_bytes"] = UInt64(2_147_483_656)
        resources["scratch_storage"] = observed
        check("bound capacity and exact launcher threshold", resources, accepted: true)
        var memoryReport = resources
        memoryReport["schema_version"] = 7
        memoryReport["host_memory"] = ["available_bytes": 0, "total_bytes": 4096]
        check("known zero available memory", memoryReport, accepted: true)
        var volumeReport = memoryReport
        volumeReport["schema_version"] = 8
        volumeReport.removeValue(forKey: "launcher_minimum_free_bytes")
        var volumePlan = resourcePlan
        volumePlan["disk_admission"] = ["status": "required", "minimum_free_bytes": UInt64(2_147_483_656)] as [String: Any]
        volumeReport["plans"] = [volumePlan]
        check("volume-scoped minimum", volumeReport, accepted: true)
        var overview = volumeReport
        overview["schema_version"] = 10
        overview["scope"] = "launcher_routing_overview"
        var aggregate = volumePlan
        aggregate["files_discovered"] = 2_001
        aggregate["other_files"] = 1_998
        aggregate["entries"] = []
        aggregate["relationships"] = []
        overview["plans"] = [aggregate]
        check("overview of 2,001 files", overview, accepted: true)
        var measured = overview
        measured["schema_version"] = 17
        measured["overview_estimates"] = ["conditional_copy_bytes": 123, "largest_roundtrip_jpeg_bytes": 4]
        check("overview with scan-derived byte estimates", measured, accepted: true)
        do {
            let panel = PreflightInspectorPanel(language: "en")
            try panel.loadReport(data: JSONSerialization.data(withJSONObject: measured), expectedInput: "/synthetic/preflight")
            if !panel.storage.stringValue.contains("source read buffer") || !(panel.storage.toolTip ?? "").contains("not total or peak memory") {
                failures.append("overview JPEG source buffer estimate missing")
            }
        } catch { failures.append("overview JPEG source buffer fixture failed: \(error.localizedDescription)") }
        measured["overview_estimates"] = ["conditional_copy_bytes": NSNull(), "largest_roundtrip_jpeg_bytes": 9] as [String: Any]
        check("overview with impossible JPEG size", measured)
        measured["overview_estimates"] = ["conditional_copy_bytes": NSNull(), "largest_roundtrip_jpeg_bytes": NSNull()]
        check("overview with copy overflow and no identified JPEG", measured, accepted: true)
        var specialReport = overview
        var specialPlan = aggregate
        specialPlan["excluded_non_regular_count"] = 3
        specialReport["plans"] = [specialPlan]
        check("excluded special entries", specialReport, accepted: true)
        specialPlan["excluded_non_regular_count"] = -1
        specialReport["plans"] = [specialPlan]
        check("invalid excluded special entry count", specialReport)
        var badOverview = aggregate
        badOverview["entries"] = entries
        overview["plans"] = [badOverview]
        check("overview cannot contain partial rows", overview)
        badOverview = aggregate
        badOverview["other_files"] = 1
        overview["plans"] = [badOverview]
        check("overview with conflicting totals", overview)
        badOverview["other_files"] = Int.max
        overview["plans"] = [badOverview]
        check("overview with overflowing totals", overview)
        func xmpReport(_ media: [String], _ sidecars: [String], _ matches: [[String]], _ statuses: [String]) -> [String: Any] {
            var report = volumeReport
            report["schema_version"] = 9
            var fixturePlan = volumePlan
            let mediaEntries: [[String: Any]] = media.map { name in
                var entry = entries[1]; entry["relative_path"] = name; return entry
            }
            let sidecarEntries: [[String: Any]] = sidecars.map { name in
                var entry = entries[2]; entry["relative_path"] = name; return entry
            }
            fixturePlan["entries"] = mediaEntries + sidecarEntries
            fixturePlan["files_discovered"] = media.count + sidecars.count
            fixturePlan["selected_images"] = 0
            fixturePlan["selected_videos"] = media.count
            fixturePlan["sidecars"] = sidecars.count
            fixturePlan["selected_media_bytes"] = media.count * 4
            fixturePlan["disk_admission"] = ["status": "required", "minimum_free_bytes": UInt64(2_147_483_648 + media.count * 4)] as [String: Any]
            fixturePlan["relationships"] = sidecars.enumerated().map { index, sidecar in
                ["kind": "xmp_filename", "source_relative_path": sidecar, "match_basis": "adjacent_xmp_name",
                 "status": statuses[index], "candidate_relative_paths": matches[index], "candidate_count": matches[index].count,
                 "candidates_truncated": false, "verified": false] as [String: Any]
            }
            report["plans"] = [fixturePlan]
            report["workers"] = [(["name": "vid", "path": "/synthetic/bin/vid", "status": "available", "bytes": 4,
                                   "executable_check": "unix_mode_bits"] as [String: Any])]
            return report
        }
        var linked = xmpReport(["linked.mov"], [], [], [])
        do {
            var report = linked
            guard var linkPlan = (report["plans"] as? [[String: Any]])?.first,
                  var linkEntries = linkPlan["entries"] as? [[String: Any]], var link = linkEntries.first else {
                throw NSError(domain: "MFBPreflight", code: 1)
            }
            link["relative_path"] = "linked.AAE"
            link["route"] = "copy_only"
            link["selected"] = false
            link["bytes"] = 999
            link["source_leaf_symlink"] = true
            link["action"] = "retain"
            link["reason"] = "source_leaf_symlink"
            linkEntries.append(link)
            linkPlan["entries"] = linkEntries
            linkPlan["files_discovered"] = 2
            linkPlan["other_files"] = 1
            linkPlan["relationships"] = [["kind": "aae_filename", "source_relative_path": "linked.AAE",
                "match_basis": "adjacent_aae_name", "status": "candidate", "candidate_relative_paths": ["linked.mov"],
                "candidate_count": 1, "candidates_truncated": false, "verified": false]]
            report["schema_version"] = 20
            linkPlan["input_kind"] = "directory"
            report["plans"] = [linkPlan]
            let data = try JSONSerialization.data(withJSONObject: report)
            let snapshot = try PreflightSnapshot.decode(data, expectedInput: "/synthetic/preflight")
            if snapshot.plans[0].conditionalCopyBytes != 0 { failures.append("link counted as conditional copy") }
            for language in ["en", "zh-Hans", "ja"] {
                let panel = PreflightInspectorPanel(language: language)
                try panel.loadReport(data: data, expectedInput: "/synthetic/preflight")
                if panel.reasonText("source_leaf_symlink").isEmpty { failures.append("link reason missing in \(language)") }
            }
            var solo = linkPlan
            solo["input"] = "/synthetic/linked.AAE"
            solo["input_kind"] = "file"
            solo["entries"] = [link]
            solo["files_discovered"] = 1
            solo["selected_videos"] = 0
            solo["selected_media_bytes"] = 0
            solo["relationships"] = []
            solo["disk_admission"] = ["status": "not_required"]
            var soloReport = report
            soloReport["plans"] = [solo]
            soloReport["workers"] = []
            soloReport["scratch_storage"] = NSNull()
            soloReport["host_memory"] = NSNull()
            _ = try PreflightSnapshot.decode(JSONSerialization.data(withJSONObject: soloReport), expectedInput: "/synthetic/linked.AAE")
            solo["input_kind"] = "directory"
            soloReport["plans"] = [solo]
            do {
                _ = try PreflightSnapshot.decode(JSONSerialization.data(withJSONObject: soloReport), expectedInput: "/synthetic/linked.AAE")
                failures.append("directory with same-named AAE accepted without relationship")
            } catch {}
            report["schema_version"] = 19
            linkPlan.removeValue(forKey: "input_kind")
            report["plans"] = [linkPlan]
            check("old schema rejects copy-only link observation", report)
            link["action"] = "copy_after_success"
            linkEntries[1] = link
            linkPlan["entries"] = linkEntries
            report["schema_version"] = 20
            linkPlan["input_kind"] = "directory"
            report["plans"] = [linkPlan]
            check("copy-only link cannot be copied", report)
        } catch { failures.append("copy-only link fixture failed: \(error.localizedDescription)") }
        var aaeReport = linked
        aaeReport["schema_version"] = 19
        if var aaePlan = (aaeReport["plans"] as? [[String: Any]])?.first,
           var aaeEntries = aaePlan["entries"] as? [[String: Any]], var aae = aaeEntries.first {
            aae["relative_path"] = "LINKED.AAE"
            aae["route"] = "copy_only"
            aae["selected"] = false
            aae["action"] = "copy_after_success"
            aae["reason"] = "non_media_copy_is_conditional_on_successful_adjacent_processing"
            aaeEntries.append(aae)
            aaePlan["entries"] = aaeEntries
            aaePlan["files_discovered"] = 2
            aaePlan["other_files"] = 1
            let relation: [String: Any] = ["kind": "aae_filename", "source_relative_path": "LINKED.AAE",
                "match_basis": "adjacent_aae_name", "status": "candidate", "candidate_relative_paths": ["linked.mov"],
                "candidate_count": 1, "candidates_truncated": false, "verified": false]
            aaePlan["relationships"] = [relation]
            aaeReport["plans"] = [aaePlan]
            check("directory AAE candidate", aaeReport, accepted: true)
            var badRelation = relation
            badRelation["verified"] = true
            aaePlan["relationships"] = [badRelation]
            aaeReport["plans"] = [aaePlan]
            check("directory AAE ownership is unverified", aaeReport)
        } else { failures.append("invalid directory AAE fixture") }
        var singleReport = linked
        singleReport["schema_version"] = 15
        if var singlePlan = (singleReport["plans"] as? [[String: Any]])?.first {
            singlePlan["single_file_xmp"] = ["status": "candidate", "candidate_relative_path": "linked.xmp"]
            singleReport["plans"] = [singlePlan]
            check("single-file XMP candidate", singleReport, accepted: true)
            var paired = singleReport
            paired["schema_version"] = 18
            check("missing single-file AAE observation", paired)
            var companions = singlePlan
            companions["single_file_aae"] = ["status": "candidate", "candidate_relative_path": "LINKED.AaE"]
            paired["plans"] = [companions]
            check("single-file AAE candidate", paired, accepted: true)
            companions["single_file_aae"] = ["status": "candidate", "candidate_relative_path": "linked.mov.AAE"]
            paired["plans"] = [companions]
            check("compound AAE name is not a supported match", paired)
            singlePlan["single_file_xmp"] = ["status": "candidate", "candidate_relative_path": "../bad.xmp"]
            singleReport["plans"] = [singlePlan]
            check("unsafe single-file XMP path", singleReport)
        } else { failures.append("invalid single-file XMP fixture") }
        var specialSnapshot = linked
        specialSnapshot["schema_version"] = 14
        if var specialPlan = (specialSnapshot["plans"] as? [[String: Any]])?.first {
            specialPlan["excluded_non_regular_count"] = 3
            specialSnapshot["plans"] = [specialPlan]
            check("special entries in detailed report", specialSnapshot, accepted: true)
        } else { failures.append("invalid special-entry fixture") }
        var documentReport = xmpReport(["clip.mov"], ["clip.xmp"], [["clip.mov"]], ["candidate"])
        if var fixture = (documentReport["plans"] as? [[String: Any]])?.first,
           var relation = (fixture["relationships"] as? [[String: Any]])?.first {
            relation["match_basis"] = "xmp_document_id"
            for (version, status, verified, accepted) in [(13, "document_id_text_match", false, true),
                (13, "document_id_text_differ", false, true), (13, "document_id_text_match", true, false),
                (12, "document_id_text_match", false, false)] {
                documentReport["schema_version"] = version
                relation["status"] = status
                relation["verified"] = verified
                fixture["relationships"] = [relation]
                documentReport["plans"] = [fixture]
                check("XMP document ID \(version) \(status) \(verified)", documentReport, accepted: accepted)
            }
        } else { failures.append("invalid XMP document ID fixture") }
        var fidelityReport = xmpReport(["misnamed.mov"], [], [], [])
        fidelityReport["schema_version"] = 12
        if var imagePlan = (fidelityReport["plans"] as? [[String: Any]])?.first,
           var image = (imagePlan["entries"] as? [[String: Any]])?.first {
            let jpeg = ["source_format": "jpeg", "source_semantics": "jpeg_reconstruction"]
            image["img_fidelity"] = jpeg
            imagePlan["entries"] = [image]
            fidelityReport["plans"] = [imagePlan]
            check("video cannot claim IMG fidelity", fidelityReport)
            image["route"] = "image"
            image["action"] = "submit_img"
            image["reason"] = "content_routed_to_image_worker"
            imagePlan["selected_images"] = 1
            imagePlan["selected_videos"] = 0
            fidelityReport["workers"] = [["name": "img", "path": "/synthetic/bin/img", "status": "available",
                "bytes": 4, "executable_check": "unix_mode_bits"] as [String: Any]]
            for (format, semantics, accepted) in [("jpeg", "jpeg_reconstruction", true), ("png", "confirmed_lossless", true),
                  ("webp", "unknown", true), ("avif", "confirmed_lossless", false), ("jpeg", "unknown", false)] {
                image["img_fidelity"] = ["source_format": format, "source_semantics": semantics]
                imagePlan["entries"] = [image]
                fidelityReport["plans"] = [imagePlan]
                check("scan-only fidelity \(format) \(semantics)", fidelityReport, accepted: accepted)
                if accepted {
                    do {
                        let data = try JSONSerialization.data(withJSONObject: fidelityReport)
                        let snapshot = try PreflightSnapshot.decode(data, expectedInput: "/synthetic/preflight")
                        let expected: UInt64? = format == "jpeg" ? 4 : nil
                        if snapshot.plans[0].largestRoundtripJPEGBytes != expected {
                            failures.append("wrong JPEG verification copy size for \(format)")
                        }
                        if format == "jpeg" {
                            let panel = PreflightInspectorPanel(language: "en")
                            try panel.loadReport(data: data, expectedInput: "/synthetic/preflight")
                            if !panel.storage.stringValue.contains("source read buffer")
                                || !(panel.storage.toolTip ?? "").contains("not total or peak memory") {
                                failures.append("JPEG source buffer estimate or its limits missing")
                            }
                        }
                    } catch { failures.append("unreadable JPEG size fixture: \(error.localizedDescription)") }
                }
            }
        } else { failures.append("invalid IMG fidelity fixture") }
        linked["schema_version"] = 11
        if var linkPlan = (linked["plans"] as? [[String: Any]])?.first,
           var link = (linkPlan["entries"] as? [[String: Any]])?.first {
            link["source_leaf_symlink"] = true
            link["action"] = "retain"
            link["reason"] = "source_leaf_symlink"
            linkPlan["entries"] = [link]
            linked["plans"] = [linkPlan]
            check("selected media link is retained", linked, accepted: true)
            link["action"] = "submit_vid"
            linkPlan["entries"] = [link]
            linked["plans"] = [linkPlan]
            check("selected media link cannot be submitted", linked)
        } else {
            failures.append("invalid link fixture")
        }
        var wrapped = xmpReport(["wrapped.mov"], [], [], [])
        wrapped["schema_version"] = 16
        if var wrappedPlan = (wrapped["plans"] as? [[String: Any]])?.first,
           var entry = (wrappedPlan["entries"] as? [[String: Any]])?.first {
            entry["suspected_wrapper_or_inspection_failed"] = true
            entry["action"] = "retain"
            entry["reason"] = "suspected_wrapper_or_inspection_failed"
            wrappedPlan["entries"] = [entry]
            wrapped["plans"] = [wrappedPlan]
            check("suspected selected media retained", wrapped, accepted: true)
            var copyOnly = entry
            copyOnly["relative_path"] = "wrapped-copy.mov"
            copyOnly["route"] = "copy_only"
            copyOnly["selected"] = false
            wrappedPlan["entries"] = [entry, copyOnly]
            wrappedPlan["files_discovered"] = 2
            wrappedPlan["other_files"] = 1
            wrapped["plans"] = [wrappedPlan]
            check("mixed suspected media and copy-only retained", wrapped, accepted: true)
            wrappedPlan["files_discovered"] = 1
            wrappedPlan["other_files"] = 0
            entry["action"] = "submit_vid"
            wrappedPlan["entries"] = [entry]
            wrapped["plans"] = [wrappedPlan]
            check("suspected media cannot be submitted", wrapped)
            entry["action"] = "retain"
            entry["suspected_wrapper_or_inspection_failed"] = false
            wrappedPlan["entries"] = [entry]
            wrapped["plans"] = [wrappedPlan]
            check("invalid wrapper observation rejected", wrapped)
        } else { failures.append("invalid suspected wrapper fixture") }
        let caseReport = xmpReport(["clip.mp4"], ["CLIP.Mp4.XMP"], [["clip.mp4"]], ["candidate"])
        check("v9 case-insensitive full name", caseReport, accepted: true)
        do {
            let panel = PreflightInspectorPanel(language: "en")
            try panel.loadReport(data: JSONSerialization.data(withJSONObject: caseReport), expectedInput: "/synthetic/preflight")
            panel.table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
            panel.tableViewSelectionDidChange(Notification(name: NSTableView.selectionDidChangeNotification))
            if !panel.detail.string.contains("CLIP.Mp4.XMP") || !panel.detail.string.contains(panel.relationshipText("candidate")) {
                failures.append("v9 media detail omitted the candidate XMP")
            }
            try panel.loadReport(data: JSONSerialization.data(withJSONObject: original), expectedInput: "/synthetic/preflight")
            panel.table.selectRowIndexes(IndexSet(integer: 0), byExtendingSelection: false)
            panel.tableViewSelectionDidChange(Notification(name: NSTableView.selectionDidChangeNotification))
            if panel.detail.string.contains(".jpg.xmp") { failures.append("legacy media detail gained reverse XMP evidence") }
        } catch { failures.append("XMP media detail fixture failed: \(error.localizedDescription)") }
        check("v9 Unicode lowercase", xmpReport(["Ä.MP4"], ["ä.mp4.xmp"], [["Ä.MP4"]], ["candidate"]), accepted: true)
        check("v9 full name and another stem", xmpReport(["clip.mp4", "clip.mp4.mov"], ["clip.mp4.xmp"],
            [["clip.mp4", "clip.mp4.mov"]], ["ambiguous"]), accepted: true)
        check("v9 shared stem", xmpReport(["clip.mp4", "clip.mov"], ["clip.xmp"],
            [["clip.mp4", "clip.mov"]], ["ambiguous"]), accepted: true)
        check("v9 duplicate sidecars", xmpReport(["clip.mp4"], ["clip.xmp", "CLIP.MP4.XMP"],
            [["clip.mp4"], ["clip.mp4"]], ["ambiguous", "ambiguous"]), accepted: true)
        check("v9 duplicate sidecars cannot claim uniqueness", xmpReport(["clip.mp4"], ["clip.xmp", "CLIP.MP4.XMP"],
            [["clip.mp4"], ["clip.mp4"]], ["candidate", "candidate"]))
        check("v9 XMP-suffixed media route", xmpReport(["clip.xmp"], ["clip.xmp.xmp"], [["clip.xmp"]], ["candidate"]), accepted: true)
        check("v9 extensionless media counted once", xmpReport(["clip"], ["clip.xmp"], [["clip"]], ["candidate"]), accepted: true)
        check("v9 directory bytes remain distinct", xmpReport(["A/clip.mp4"], ["a/clip.xmp"], [[]], ["unmatched"]), accepted: true)
        check("v9 Unicode directory bytes remain distinct", xmpReport(["é/clip.mp4"], ["e\u{0301}/clip.xmp"], [[]], ["unmatched"]), accepted: true)
        check("v9 candidate order must match inventory", xmpReport(["clip.mp4", "clip.mov"], ["clip.xmp"],
            [["clip.mov", "clip.mp4"]], ["ambiguous"]))
        volumePlan["disk_admission"] = ["status": "required", "minimum_free_bytes": UInt64(2_147_483_655)] as [String: Any]
        volumeReport["plans"] = [volumePlan]
        check("understated volume minimum", volumeReport)
        volumePlan["disk_admission"] = ["status": "not_required"]
        volumeReport["plans"] = [volumePlan]
        check("selected media require volume admission", volumeReport)
        volumePlan["disk_admission"] = ["status": "unknown"]
        volumePlan["storage"] = ["status": "unknown", "directory": NSNull(), "available_bytes": NSNull(),
            "diagnostic": "synthetic unbound volume"] as [String: Any]
        volumeReport["plans"] = [volumePlan]
        check("unknown volume identity", volumeReport, accepted: true)
        memoryReport["host_memory"] = NSNull()
        check("unavailable memory probe", memoryReport, accepted: true)
        memoryReport["host_memory"] = ["available_bytes": 4097, "total_bytes": 4096]
        check("inconsistent host memory", memoryReport)
        var invalidResources = resources
        invalidResources["launcher_minimum_free_bytes"] = UInt64(2_147_483_655)
        check("understated launch threshold", invalidResources)
        invalidResources = resources
        invalidResources["scratch_storage"] = NSNull()
        check("absent scratch observation", invalidResources)
        resourcePlan["storage_scope"] = "input"
        invalidResources = resources
        invalidResources["plans"] = [resourcePlan]
        check("misbound storage scope", invalidResources)
        resourcePlan["output_requested"] = NSNull()
        resources["plans"] = [resourcePlan]
        check("implicit destination uses input filesystem", resources, accepted: true)
        for (field, value) in [("status", "guessed"), ("directory", "relative"),
            ("available_bytes", -1), ("available_bytes", true), ("diagnostic", "unexpected")] as [(String, Any)] {
            var invalid = observed
            invalid[field] = value
            capacityPlan["storage"] = invalid
            capacityReport["plans"] = [capacityPlan]
            check("invalid storage \(field)", capacityReport)
        }
        var unknown: [String: Any] = ["status": "unknown", "directory": NSNull(),
            "available_bytes": NSNull(), "diagnostic": "probe failed"]
        capacityPlan["storage"] = unknown
        capacityReport["plans"] = [capacityPlan]
        check("unknown capacity with diagnostic", capacityReport, accepted: true)
        unknown["available_bytes"] = UInt64(0)
        capacityPlan["storage"] = unknown
        capacityReport["plans"] = [capacityPlan]
        check("unknown capacity guessed zero", capacityReport)
        for (name, value) in [("schema_version", 1), ("schema_version", 2), ("execution_started", true)] as [(String, Any)] {
            var object = original
            object[name] = value
            check(name, object)
        }
        var missing = original
        missing.removeValue(forKey: "workers")
        check("missing workers field", missing)
        missing["workers"] = []
        check("missing selected worker", missing)
        for (name, value) in [("selected_images", 2), ("selected_media_bytes", 9),
            ("input", "/different/input"), ("output_requested", "relative/output")] as [(String, Any)] {
            var changed = plan
            changed[name] = value
            var object = original
            object["plans"] = [changed]
            check(name, object)
        }
        for path in ["../outside.jpg", "/outside.jpg", "inside/../outside.jpg", "name\0.jpg",
            entries[1]["relative_path"] as? String ?? ""] {
            var changed = entries
            changed[0]["relative_path"] = path
            var changedPlan = plan
            changedPlan["entries"] = changed
            var object = original
            object["plans"] = [changedPlan]
            check("relative path \(path)", object)
        }
        for (name, value) in [("candidate_count", 2), ("verified", true), ("candidates_truncated", true),
            ("candidate_relative_paths", ["foreign.mov"])] as [(String, Any)] {
            var changed = relationships
            changed[0][name] = value
            var changedPlan = plan
            changedPlan["relationships"] = changed
            var object = original
            object["plans"] = [changedPlan]
            check(name, object)
        }
        var canonicalEntries = entries
        for path in ["\u{00e9}.txt", "e\u{0301}.txt"] {
            canonicalEntries.append(["relative_path": path, "route": "copy_only", "selected": false,
                "bytes": 1, "content_blake3": String(repeating: "a", count: 64), "xmp_xml": NSNull(), "action": "copy_after_success",
                "reason": "non_media_copy_is_conditional_on_successful_adjacent_processing"])
        }
        var canonicalPlan = plan
        canonicalPlan["entries"] = canonicalEntries
        canonicalPlan["files_discovered"] = canonicalEntries.count
        canonicalPlan["other_files"] = 2
        var canonicalReport = original
        canonicalReport["plans"] = [canonicalPlan]
        check("byte-distinct Unicode paths", canonicalReport, accepted: true)
        var boundaryEntries = entries
        for index in 0..<1_997 {
            boundaryEntries.append(["relative_path": "other\(index).txt", "route": "copy_only",
                "selected": false, "bytes": 1, "content_blake3": String(repeating: "a", count: 64), "xmp_xml": NSNull(), "action": "copy_after_success",
                "reason": "non_media_copy_is_conditional_on_successful_adjacent_processing"])
        }
        plan["entries"] = boundaryEntries
        plan["files_discovered"] = boundaryEntries.count
        plan["other_files"] = 1_997
        var boundaryReport = original
        boundaryReport["plans"] = [plan]
        check("2,000-entry limit", boundaryReport, accepted: true)
        boundaryEntries.append(boundaryEntries[0])
        plan["entries"] = boundaryEntries
        plan["files_discovered"] = boundaryEntries.count
        boundaryReport["plans"] = [plan]
        check("2,001 entries", boundaryReport)
        do {
            _ = try PreflightSnapshot.decode(Data(repeating: 32, count: 1_048_577), expectedInput: "/synthetic/preflight")
            failures.append("oversized preflight accepted")
        } catch { }
        return failures
    }

    func showTestFixture() {
        do {
            let directory = String(repeating: "synthetic-long-directory/", count: 12)
            try showReport(data: JSONSerialization.data(withJSONObject: Self.fixture(directory: directory)), expectedInput: "/synthetic/preflight")
        } catch { showError(error.localizedDescription) }
    }
}
