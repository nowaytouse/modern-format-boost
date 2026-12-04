# Pemia

<img src="docs/assets/pemia-logo.png" alt="Pemia" width="128" height="128">

Pemia is a native macOS app for optimizing image, animation and video collections. Its desktop interface is available in English, 简体中文 and 日本語.

[简体中文](docs/README_ZH.md) · [Release notes](docs/CHANGELOG.md) · [Documentation](docs/README.md)

## Using the app

Open **Pemia.app**, select a file or folder and choose a media operation. **IMG** handles stills. **VID** handles animation and video. Advanced IMG and Advanced VID expose additional processing for inputs that require it.

Choose the delivery profile on the home screen or in Settings. Apple Archive supports optional Apple Photos delivery. Distribution targets local or web delivery with AV1 video and AVIF animation. FluxDown uses a separate [real-time worker](integrations/media-router/) with its own input and receipt contract.

Choose **Meme mode (AVIF)** directly from the operation menu to make static images for sharing. It clears removable EXIF, XMP and IPTC metadata. The Photos checkbox selects the destination independently of the default delivery profile. After successful delivery verification, Pemia removes the corresponding local source.

A successful conversion must meet its verification and size requirements. An original already suitable for delivery can keep its original bytes. A verified local IMG delivery can remove its corresponding source. Photos delivery and source cleanup have separate receipts. If verification is incomplete, consult the processing history before retrying.

## Logs and settings

GUI diagnostics default to warnings. File logging defaults to debug. Both thresholds can be changed independently. Performance settings also expose low-memory mode and time limits for FFmpeg and FFprobe, and an idle timeout for reversible JPEG transcoding. New installations keep runtime data in `~/.pemia`. An existing installation can continue using its original state root so its saved jobs can resume.

## Building on macOS

From the checkout, use the project’s Smart Build command. It builds the workers, assembles the native app, signs it, verifies the bundle and publishes it in the project directory.

```sh
cargo run --locked --release -p dev --bin smart_build -- --gui
```

The macOS build uses Homebrew codec libraries, including x264, vvenc, vvdec and libheif. Media operations also use external tools such as cjxl, djxl, ffmpeg and ExifTool. Install the required tools and libraries before opening the app. A local build requires a code-signing identity. See the [documentation map](docs/README.md) and [license](LICENSE).
