// SPDX-License-Identifier: MPL-2.0

//! Best-effort Linux hardware evidence for profile matching.

use std::fmt::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HardwareEvidence {
    pub edid_hash: Option<String>,
    pub drm_path: Option<String>,
    pub dock_id: Option<String>,
}

#[must_use]
pub fn probe(connector: &str) -> HardwareEvidence {
    probe_at(Path::new("/sys/class/drm"), connector)
}

fn probe_at(root: &Path, connector: &str) -> HardwareEvidence {
    let Some(path) = connector_path(root, connector) else {
        return HardwareEvidence::default();
    };
    let edid_hash = std::fs::read(path.join("edid"))
        .ok()
        .filter(|bytes| !bytes.is_empty())
        .map(|bytes| {
            Sha256::digest(bytes)
                .iter()
                .fold(String::with_capacity(64), |mut hash, byte| {
                    let _ = write!(hash, "{byte:02x}");
                    hash
                })
        });
    HardwareEvidence {
        edid_hash,
        drm_path: std::fs::canonicalize(&path)
            .ok()
            .and_then(|path| path.to_str().map(ToOwned::to_owned)),
        dock_id: dock_identity(&path),
    }
}

fn connector_path(root: &Path, connector: &str) -> Option<PathBuf> {
    let suffix = format!("-{connector}");
    let mut candidates = std::fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(&suffix))
        })
        .collect::<Vec<_>>();
    candidates.sort();
    (candidates.len() == 1).then(|| candidates.remove(0))
}

fn dock_identity(connector_path: &Path) -> Option<String> {
    let device = std::fs::canonicalize(connector_path.join("device")).ok()?;
    for ancestor in device.ancestors().take(8) {
        let vendor = read_trimmed(ancestor.join("idVendor"));
        let product = read_trimmed(ancestor.join("idProduct"));
        let serial = read_trimmed(ancestor.join("serial"));
        if let (Some(vendor), Some(product), Some(serial)) = (vendor, product, serial)
            && !serial.is_empty()
        {
            return Some(format!("{vendor}:{product}:{serial}"));
        }
    }
    None
}

fn read_trimmed(path: PathBuf) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_requires_a_unique_connector_and_hashes_nonempty_edid() {
        let root =
            std::env::temp_dir().join(format!("cosmic-display-hardware-{}", std::process::id()));
        let connector = root.join("card0-DP-1");
        std::fs::create_dir_all(&connector).unwrap();
        std::fs::write(connector.join("edid"), b"fixture-edid").unwrap();

        let evidence = probe_at(&root, "DP-1");

        assert!(evidence.edid_hash.is_some());
        assert!(
            evidence
                .drm_path
                .as_deref()
                .is_some_and(|path| path.ends_with("card0-DP-1"))
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
