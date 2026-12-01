# Changelog

## [0.13.0] — Pemia

The hosted desktop build targets Apple Silicon on macOS 15 or later and uses Homebrew codecs. The app is ad-hoc signed on the hosted runner. The FluxDown integration is published as a separate worker.

- The native macOS app adopts the Pemia name and separate artwork for image and video operations.
- IMG and VID are the primary still and moving-media operations. Advanced modes remain available. Apple Archive and Distribution are desktop delivery profiles. FluxDown has a dedicated real-time worker.
- File and GUI diagnostics have independent thresholds. Structured logs preserve complete events across rotation. Fresh installations use the Pemia state directory.
- Existing animated GIF and HEVC MOV originals share one VID operation. Animation conversion compares the full timeline, frame delays and pixels. A retained original and a published smaller file have separate outcomes.
- Image delivery checks distinguish container-specific metadata from portable metadata and retain the source when a required verification fails.

## [0.12.0] — Desktop delivery and recovery

- Added the native macOS application, Apple Photos import receipts, resumable processing, staged publication and fresh verification before source cleanup.
- Expanded JPEG reconstruction, still-image losslessness detection, effort exploration and sidecar handling. Animated GIF and HEVC MOV originals gained dedicated admission checks.
- Smart Build assembles and verifies the macOS bundle and its workers.

## 0.11 series — Media integrity

Image and video pipelines added stronger conversion, metadata and output-size checks. Later desktop releases build on these verification contracts.

## 0.10 and earlier — Media pipeline

Introduced the image and video processing tools, codec integrations and developer tooling. Published builds retain their version tags and release notes on GitHub.
