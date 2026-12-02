//! Historical evidence of a fresh decoder run at a journaled JPEG source-cleanup boundary.

use super::{JpegExecutionAttempt, WorkingCopyMarker, canonical_bytes};
use crate::image::fast_img::FinalJpegDecode;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FinalDecodeReceipt {
    schema_version: u8,
    task_key: String,
    source_relative: String,
    output_relative: String,
    attempt: Option<JpegExecutionAttempt>,
    execution: FinalJpegDecode,
}

impl FinalDecodeReceipt {
    pub(super) fn from_execution(
        marker: &WorkingCopyMarker,
        task_key: &str,
        source: &str,
        execution: &FinalJpegDecode,
        attempt: Option<&JpegExecutionAttempt>,
    ) -> Result<Self> {
        let receipt = Self {
            schema_version: 1,
            task_key: task_key.to_owned(),
            source_relative: source.to_owned(),
            output_relative: marker
                .blake3_log
                .get(source)
                .and_then(|v| v.out_rel.clone())
                .context("Final JPEG decode has no recorded output")?,
            attempt: attempt.cloned(),
            execution: execution.clone(),
        };
        receipt.validate(marker, task_key, source)?;
        Ok(receipt)
    }

    fn validate(&self, marker: &WorkingCopyMarker, key: &str, source: &str) -> Result<()> {
        let outcome = marker
            .blake3_log
            .get(source)
            .context("Final JPEG decode source is unknown")?;
        let proof = &self.execution;
        let command = &proof.decoder;
        super::jpeg_execution::validate_invocation(command)?;
        let argv = &command.argv;
        let expected_input = marker.working_copy.join(&self.output_relative);
        let temp = Path::new(&argv[1]);
        ensure!(
            self.schema_version == 1
                && self.task_key == key
                && self.source_relative == source
                && marker.strategy == "jxl"
                && marker.primary_cleanup_journal
                && outcome.out_rel.as_deref() == Some(&self.output_relative)
                && outcome.src == proof.source_blake3
                && outcome.out == proof.output_blake3
                && proof.source_blake3 == proof.reconstructed_blake3
                && super::cleanup::hash_is_valid(&proof.source_blake3)
                && super::cleanup::hash_is_valid(&proof.output_blake3)
                && argv[0] == crate::safe_path_arg(&expected_input)
                && temp.is_absolute()
                && temp
                    .extension()
                    .is_some_and(|v| v.eq_ignore_ascii_case("jpg"))
                && (argv.len() == 2 || (argv.len() == 3 && argv[2] == "--reconstruct_jpeg")),
            "Final JPEG decoder evidence does not match the cleanup source and output"
        );
        if let Some(attempt) = &self.attempt {
            ensure!(
                attempt
                    .run_id
                    .iter()
                    .chain([&attempt.invocation_id])
                    .all(|id| !id.is_empty()
                        && id.len() <= 256
                        && id.bytes().all(|byte| byte.is_ascii_graphic())),
                "Final JPEG decode attempt identity is invalid"
            );
        }
        Ok(())
    }

    pub(super) fn store(&self, tx: &Connection) -> Result<()> {
        let payload = canonical_bytes(self)?;
        ensure!(
            payload.len() <= 32768,
            "Final JPEG decode receipt exceeds its size limit"
        );
        let digest = blake3::hash(&payload);
        let args = params![
            self.task_key,
            self.source_relative,
            digest.as_bytes().as_slice(),
            payload
        ];
        tx.execute(
            "INSERT INTO fast_img_final_jpeg_decode(task_key,source_rel,receipt_key,payload)
            VALUES(?1,?2,?3,?4) ON CONFLICT(task_key,source_rel,receipt_key) DO NOTHING",
            args,
        )?;
        let exact: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM fast_img_final_jpeg_decode
            WHERE task_key=?1 AND source_rel=?2 AND receipt_key=?3 AND payload=?4)",
            args,
            |row| row.get(0),
        )?;
        ensure!(exact, "Final JPEG decode receipt was not persisted");
        Ok(())
    }
}

fn read_row(row: &Row<'_>, marker: &WorkingCopyMarker, key: &str) -> Result<FinalDecodeReceipt> {
    let source = row.get_ref(0)?.as_str()?;
    let digest = row.get_ref(1)?.as_blob()?;
    let payload = row.get_ref(2)?.as_blob()?;
    ensure!(
        payload.len() <= 32768 && blake3::hash(payload).as_bytes().as_slice() == digest,
        "Final JPEG decode receipt hash does not match"
    );
    let receipt: FinalDecodeReceipt = serde_json::from_slice(payload)?;
    receipt.validate(marker, key, source)?;
    ensure!(
        row.get::<_, bool>(3)?,
        "Final JPEG decode receipt has no media cleanup intent"
    );
    Ok(receipt)
}

const SELECT_EVIDENCE: &str = "SELECT d.source_rel,d.receipt_key,d.payload,EXISTS(
    SELECT 1 FROM fast_img_primary_cleanup c WHERE c.task_key=d.task_key
    AND c.source_rel=d.source_rel AND c.entry_rel=d.source_rel AND c.kind='media')
    FROM fast_img_final_jpeg_decode d WHERE d.task_key=?1";

pub(super) fn latest(
    conn: &Connection,
    key: &str,
    marker: &WorkingCopyMarker,
    source: &str,
) -> Result<Option<FinalDecodeReceipt>> {
    conn.query_row(
        &format!("{SELECT_EVIDENCE} AND d.source_rel=?2 ORDER BY d.ordinal DESC LIMIT 1"),
        params![key, source],
        |row| Ok(read_row(row, marker, key)),
    )
    .optional()?
    .transpose()
}

pub(super) fn validate_all(conn: &Connection, key: &str, marker: &WorkingCopyMarker) -> Result<()> {
    let mut statement = conn.prepare(SELECT_EVIDENCE)?;
    let mut rows = statement.query([key])?;
    while let Some(row) = rows.next()? {
        read_row(row, marker, key)?;
    }
    Ok(())
}
