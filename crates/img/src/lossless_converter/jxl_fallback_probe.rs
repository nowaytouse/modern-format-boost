//! Same-search evidence for each authorized `ImageMagick` fallback attempt.

use super::{JxlProbeContext, JxlProbeRunner, verify_jxl_health};
use foundation::infra::logging::ChildStderrReader;
use foundation::jxl_utils::{
    ImagemagickCjxlPipelineRequest, ImagemagickPipelineResult, JxlFallbackChild,
};
use std::io::{self, Read};
use std::path::Path;
use std::process::{ChildStdout, Command, Stdio};

// Large rasters keep the normal streaming pipeline and never allocate an entire prepared PNG.
const MAX_PREPARED_BYTES: usize = 1024 * 1024;

enum Prepared<'a> {
    Png(Vec<u8>),
    Stream(
        Vec<u8>,
        ChildStdout,
        JxlFallbackChild<'a>,
        ChildStderrReader,
    ),
    Failed(String),
}

fn required_pipe<T>(
    pipe: Option<T>,
    child: &mut JxlFallbackChild<'_>,
    missing: &'static str,
) -> io::Result<T> {
    if let Some(pipe) = pipe {
        return Ok(pipe);
    }
    let _ = child.process.kill();
    child.wait()?;
    Err(io::Error::other(missing))
}

fn prepare_png<'a>(
    mut command: Command,
    request: ImagemagickCjxlPipelineRequest<'_>,
    stage: &'a str,
) -> io::Result<Prepared<'a>> {
    let mut child = request.spawn_child(
        command.stdout(Stdio::piped()).stderr(Stdio::piped()),
        "magick",
        stage,
    )?;
    let mut stream = required_pipe(
        child.process.stdout.take(),
        &mut child,
        "ImageMagick stdout pipe unavailable",
    )?;
    let stderr = ChildStderrReader::start(child.process.stderr.take());
    let mut bytes = Vec::new();
    let read = stream
        .by_ref()
        .take((MAX_PREPARED_BYTES + 1) as u64)
        .read_to_end(&mut bytes);
    if read.is_ok() && bytes.len() > MAX_PREPARED_BYTES {
        tracing::debug!(target: "mfb.algorithm", pid = child.process.id(), stage,
            distance = %request.distance, effort = request.effort, prefix_bytes = bytes.len(),
            "JXL fallback PNG switched to streaming");
        return Ok(Prepared::Stream(bytes, stream, child, stderr));
    }
    drop(stream);
    if read.is_err() && child.process.try_wait()?.is_none() {
        let _ = child.process.kill();
    }
    let status = child.wait()?;
    let message = stderr.finish()?;
    read?;
    if status.success() {
        tracing::debug!(target: "mfb.algorithm", pid = child.process.id(), stage,
            distance = %request.distance, effort = request.effort, png_bytes = bytes.len(),
            "JXL fallback PNG buffered");
        Ok(Prepared::Png(bytes))
    } else {
        Ok(Prepared::Failed(format!("ImageMagick {status}: {message}")))
    }
}

fn encode_prepared(
    command: &mut Command,
    mut png: impl Read,
    starts: &mut u32,
    request: ImagemagickCjxlPipelineRequest<'_>,
    stage: &str,
) -> io::Result<ImagemagickPipelineResult> {
    let mut child = request.spawn_child(
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
        "cjxl",
        stage,
    )?;
    *starts += 1;
    let mut input = required_pipe(
        child.process.stdin.take(),
        &mut child,
        "cjxl stdin pipe unavailable",
    )?;
    let stderr = ChildStderrReader::start(child.process.stderr.take());
    let written = io::copy(&mut png, &mut input);
    drop(input);
    drop(png);
    let status = child.wait()?;
    let message = stderr.finish()?;
    if !status.success() {
        return Ok(Err((true, false, format!("cjxl {status}: {message}"))));
    }
    written?;
    Ok(Ok(()))
}

pub(super) fn validate_payload(output: &Path, expected: u64) -> Result<u64, String> {
    verify_jxl_health(output).map_err(|error| error.to_string())?;
    let actual =
        foundation::image::static_payload::jxl(output).map_err(|error| error.to_string())?;
    if actual == 0 || actual != expected {
        return Err("retained candidate payload changed during revalidation".into());
    }
    Ok(actual)
}

impl JxlProbeRunner {
    pub(super) fn prepared_fallback(
        &mut self,
        context: JxlProbeContext<'_>,
        direct_key: &str,
        request: ImagemagickCjxlPipelineRequest<'_>,
        retained_key: &mut Option<String>,
        verified_payload: &mut Option<u64>,
    ) -> io::Result<Option<ImagemagickPipelineResult>> {
        if self.large_fallback_stream || context.output.try_exists()? {
            return Ok(None);
        }
        let (mut magick, mut cjxl) = request.commands();
        let producer_key = match self.identity.prepare_pipeline_command(&mut magick, None) {
            Ok(key) => key,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let encoder_key = self
            .identity
            .prepare_pipeline_command(&mut cjxl, Some(context.output))?;
        let stage = context.stage_label;
        let prepared = prepare_png(magick, request, stage)?;
        let png = match prepared {
            Prepared::Png(bytes) => bytes,
            Prepared::Stream(prefix, stream, mut producer, diagnostic) => {
                self.large_fallback_stream = true;
                let input = io::Cursor::new(prefix).chain(stream);
                // Preserve this producer's bytes and pipe transport; further attempts stream directly.
                let encoded = encode_prepared(
                    &mut cjxl,
                    input,
                    &mut self.prepared_encoder_launches,
                    request,
                    stage,
                );
                let producer_status = producer.wait()?;
                let message = diagnostic.finish()?;
                if !producer_status.success() {
                    let mut reason = format!("ImageMagick {producer_status}: {message}");
                    let encoder_ok = match encoded? {
                        Ok(()) => true,
                        Err((_, _, cause)) => {
                            reason.push('\n');
                            reason.push_str(&cause);
                            false
                        }
                    };
                    return Ok(Some(Err((false, encoder_ok, reason))));
                }
                if encoded.as_ref().is_ok_and(Result::is_ok) {
                    tracing::debug!(target: "mfb.algorithm", pid = producer.process.id(), stage,
                        distance = %request.distance, effort = request.effort,
                        "JXL fallback PNG streamed");
                }
                return encoded.map(Some);
            }
            Prepared::Failed(message) => return Ok(Some(Err((false, false, message)))),
        };
        let (mut producer_after, _) = request.commands();
        if producer_key
            != self
                .identity
                .prepare_pipeline_command(&mut producer_after, None)?
        {
            return Err(io::Error::other(
                "ImageMagick command or executable changed during preparation",
            ));
        }
        self.check_cancelled().map_err(io::Error::other)?;
        let key = format!(
            "magick-png-v1:{direct_key}:{producer_key}:{encoder_key}:{}",
            foundation::common_utils::blake3_hex(&png)
        );
        if let Some(expected) = self.cache.take(&key, context.output)? {
            match validate_payload(context.output, expected) {
                Ok(payload) => {
                    self.reuse_hits += 1;
                    *retained_key = Some(key);
                    *verified_payload = Some(payload);
                    return Ok(Some(Ok(())));
                }
                Err(error) => {
                    self.revalidation_failures += 1;
                    foundation::log_detail!(&format!(
                        "JXL fallback candidate invalidated: {error}"
                    ));
                    foundation::io_utils::safe_remove_file(context.output)?;
                }
            }
        }
        let outcome = encode_prepared(
            &mut cjxl,
            png.as_slice(),
            &mut self.prepared_encoder_launches,
            request,
            stage,
        )?;
        let (_, mut encoder_after) = request.commands();
        if encoder_key
            != self
                .identity
                .prepare_pipeline_command(&mut encoder_after, Some(context.output))?
        {
            return Err(io::Error::other(
                "cjxl command or executable changed during fallback encoding",
            ));
        }
        if outcome.is_ok() {
            *retained_key = Some(key);
        }
        Ok(Some(outcome))
    }
}
