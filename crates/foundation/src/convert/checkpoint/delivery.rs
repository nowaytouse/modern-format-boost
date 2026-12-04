use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Component, Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct FileEvidence {
    relative: PathBuf,
    identity: crate::batch::CachedFileIdentity,
    blake3: String,
}

fn relative(root: &Path, path: &Path) -> io::Result<PathBuf> {
    let absolute = |value: &Path| {
        crate::media_conversion_gate::delivery_join_relative_to_cwd_or_err(
            value,
            "checkpoint evidence",
        )
        .map_err(io::Error::other)
    };
    let root_abs = absolute(root)?;
    let canonical_root = std::fs::canonicalize(root)?;
    let path_abs = absolute(path)?;
    let rel = path_abs
        .strip_prefix(&root_abs)
        .or_else(|_| path_abs.strip_prefix(&canonical_root))
        .map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "file is outside evidence root")
        })?;
    if rel.as_os_str().is_empty() || !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid evidence path",
        ));
    }
    Ok(rel.to_path_buf())
}

fn checked_root(root: &Path) -> io::Result<PathBuf> {
    let metadata = std::fs::symlink_metadata(root)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "evidence root must be a real directory",
        ));
    }
    std::fs::canonicalize(root)
}

impl FileEvidence {
    fn capture(root: &Path, path: &Path) -> io::Result<Self> {
        let canonical_root = checked_root(root)?;
        let relative = relative(root, path)?;
        let observation =
            crate::pipeline::gate1_resume::retained_source_observation(&canonical_root, &relative)?;
        if checked_root(root)? != canonical_root {
            return Err(io::Error::other(
                "evidence root changed while capturing delivery evidence",
            ));
        }
        Ok(Self {
            relative,
            identity: crate::batch::CachedFileIdentity::from_metadata(observation.metadata())?,
            blake3: observation.blake3().to_owned(),
        })
    }

    fn verify_present(&self, root: &Path) -> io::Result<bool> {
        if self.relative.as_os_str().is_empty()
            || !self
                .relative
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid saved evidence path",
            ));
        }
        match Self::capture(root, &root.join(&self.relative)) {
            Ok(current) if current == *self => Ok(true),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "delivered file changed; refusing replacement",
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

/// Complete source and adjacent companion observations for checkpoint reuse.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeliveryInputs {
    root: PathBuf,
    source: FileEvidence,
    xmp: Option<FileEvidence>,
    aae: Option<FileEvidence>,
}

impl DeliveryInputs {
    /// Capture the source and the unique XMP/AAE selections from a checked index.
    ///
    /// # Errors
    /// Rejects unsafe paths, ambiguous or changing companions, and failed reads.
    pub fn capture(
        root: &Path,
        path: &Path,
        sidecars: &crate::metadata::XmpSidecarIndex,
    ) -> io::Result<Self> {
        let observed_root = checked_root(root)?;
        let source = FileEvidence::capture(root, path)?;
        let xmp_path = sidecars.find(path)?;
        let aae_path = sidecars.find_aae(path)?;
        let xmp = xmp_path
            .clone()
            .map(|p| FileEvidence::capture(root, &p))
            .transpose()?;
        let aae = aae_path
            .clone()
            .map(|p| FileEvidence::capture(root, &p))
            .transpose()?;
        if sidecars.find(path)? != xmp_path
            || sidecars.find_aae(path)? != aae_path
            || checked_root(root)? != observed_root
        {
            return Err(io::Error::other(
                "companion selection changed during capture",
            ));
        }
        Ok(Self {
            root: observed_root,
            source,
            xmp,
            aae,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct DeliveryReceipt {
    pub(super) settings_id: String,
    inputs: DeliveryInputs,
    output: FileEvidence,
    aae: Option<FileEvidence>,
}

impl DeliveryReceipt {
    pub(super) fn capture(
        root: &Path,
        output: &Path,
        inputs: DeliveryInputs,
        settings_id: &str,
    ) -> io::Result<Self> {
        let observed_root = checked_root(root)?;
        let output_evidence = FileEvidence::capture(root, output)?;
        let aae = inputs
            .aae
            .as_ref()
            .map(|source| {
                let source_path = inputs.root.join(&source.relative);
                let target = crate::metadata::aae_sidecar_destination(&source_path, output)?;
                let proof = FileEvidence::capture(root, &target)?;
                if proof.blake3 != source.blake3 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "delivered AAE does not match source",
                    ));
                }
                Ok(proof)
            })
            .transpose()?;
        if checked_root(root)? != observed_root {
            return Err(io::Error::other("delivery root changed during capture"));
        }
        Ok(Self {
            settings_id: settings_id.to_owned(),
            inputs,
            output: output_evidence,
            aae,
        })
    }

    pub(super) fn matches(&self, root: &Path, inputs: &DeliveryInputs) -> io::Result<bool> {
        let observed_root = match checked_root(root) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            observed => observed?,
        };
        let mut complete = true;
        for evidence in std::iter::once(&self.output).chain(self.aae.iter()) {
            // A missing primary must not hide a conflict in a surviving companion.
            complete &= evidence.verify_present(root)?;
        }
        if checked_root(root)? != observed_root {
            return Err(io::Error::other(
                "delivery root changed during verification",
            ));
        }
        Ok(complete && &self.inputs == inputs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_tracks_input_and_output_companions_and_rejects_escape() -> io::Result<()> {
        let temp = tempfile::Builder::new().tempdir_in(".")?;
        let base = std::fs::canonicalize(temp.path())?;
        let source = base.join("source");
        let output = base.join("output");
        std::fs::create_dir(&source)?;
        std::fs::create_dir(&output)?;
        let input = source.join("image.jpg");
        let result = output.join("image.jxl");
        std::fs::write(&input, b"synthetic source")?;
        std::fs::write(source.join("image.AAE"), b"adjustment")?;
        std::fs::write(&result, b"synthetic result")?;
        std::fs::write(output.join("image.AAE"), b"adjustment")?;
        let observe =
            || crate::metadata::XmpSidecarIndex::capture_xmp_and_aae(std::slice::from_ref(&input));
        let inputs = DeliveryInputs::capture(&source, &input, &observe()?)?;
        let relative_root = temp.path().join("source");
        let relative_input = relative_root.join("image.jpg");
        let relative_index = crate::metadata::XmpSidecarIndex::capture_xmp_and_aae(
            std::slice::from_ref(&relative_input),
        )?;
        assert_eq!(
            inputs,
            DeliveryInputs::capture(&relative_root, &relative_input, &relative_index)?
        );
        let receipt = DeliveryReceipt::capture(&output, &result, inputs.clone(), "test")?;
        assert!(receipt.matches(&output, &inputs)?);
        std::fs::write(source.join("image.xmp"), b"new sidecar")?;
        let changed = DeliveryInputs::capture(&source, &input, &observe()?)?;
        assert!(!receipt.matches(&output, &changed)?);
        std::fs::write(output.join("image.AAE"), b"changed")?;
        assert_eq!(
            receipt.matches(&output, &inputs).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        std::fs::remove_file(output.join("image.AAE"))?;
        assert!(!receipt.matches(&output, &inputs)?);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(source.join("image.AAE"), output.join("image.AAE"))?;
            assert!(receipt.matches(&output, &inputs).is_err());
            std::fs::remove_file(output.join("image.AAE"))?;
            let linked_root = base.join("linked-root");
            std::os::unix::fs::symlink(&output, &linked_root)?;
            assert!(receipt.matches(&linked_root, &inputs).is_err());
        }
        let mut escaped = receipt.clone();
        escaped.output.relative = PathBuf::from("../source/image.jpg");
        assert!(escaped.matches(&output, &inputs).is_err());
        std::fs::remove_file(&result)?;
        std::fs::write(output.join("image.AAE"), b"changed")?;
        assert_eq!(
            receipt.matches(&output, &inputs).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        Ok(())
    }
}
