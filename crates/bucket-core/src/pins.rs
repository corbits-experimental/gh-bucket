use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::types::{
    BranchName, BucketManifest, BucketToken, GitOid, ManifestMember, PINS_VERSION, PinEntry,
    PinName, PinsFile, PrNumber,
};

/// Errors returned while reading or writing a pins catalog JSON file.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PinsError {
    #[error("invalid pins JSON: {0}")]
    InvalidJson(String),

    #[error("unsupported pins file version {0} (expected {PINS_VERSION})")]
    UnsupportedVersion(u8),
}

/// Summary of a member SHA update between two manifests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatedMember {
    pub branch: BranchName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<PrNumber>,
    pub old_sha: GitOid,
    pub new_sha: GitOid,
}

/// Pure structural diff between two bucket manifests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestDiff {
    pub base_changed: bool,
    pub tree_changed: bool,
    pub added: Vec<ManifestMember>,
    pub removed: Vec<ManifestMember>,
    pub updated: Vec<UpdatedMember>,
}

/// Parses a pins catalog JSON payload and validates its schema version.
///
/// # Errors
/// Returns [`PinsError::InvalidJson`] or [`PinsError::UnsupportedVersion`].
pub fn parse_pins(raw: &str) -> Result<PinsFile, PinsError> {
    let parsed: PinsFile =
        serde_json::from_str(raw).map_err(|err| PinsError::InvalidJson(err.to_string()))?;
    if parsed.version != PINS_VERSION {
        return Err(PinsError::UnsupportedVersion(parsed.version));
    }
    Ok(parsed)
}

/// Formats a [`PinsFile`] as deterministic pretty-printed JSON with a trailing newline.
///
/// # Errors
/// Returns [`PinsError::InvalidJson`] if serialization fails.
pub fn format_pins(pins: &PinsFile) -> Result<String, PinsError> {
    let mut rendered = serde_json::to_string_pretty(pins)
        .map_err(|err| PinsError::InvalidJson(err.to_string()))?;
    rendered.push('\n');
    Ok(rendered)
}

/// Inserts or replaces a named pin entry from a validated token and decoded manifest.
pub fn upsert_pin(
    pins: &mut PinsFile,
    name: PinName,
    token: BucketToken,
    manifest: &BucketManifest,
) {
    pins.pins.insert(
        name,
        PinEntry {
            token,
            repo: manifest.repo().cloned(),
            base_sha: manifest.base_sha().clone(),
            tree_sha: manifest.tree_sha().clone(),
            member_count: manifest.members().len(),
        },
    );
}

/// Computes the exact member and tree differences between two bucket manifests.
#[must_use]
pub fn diff_manifests(old: &BucketManifest, new: &BucketManifest) -> ManifestDiff {
    let old_map: BTreeMap<&BranchName, &ManifestMember> =
        old.members().iter().map(|m| (&m.branch, m)).collect();
    let new_map: BTreeMap<&BranchName, &ManifestMember> =
        new.members().iter().map(|m| (&m.branch, m)).collect();

    let mut added = Vec::new();
    let mut updated = Vec::new();
    for (&branch, &member) in &new_map {
        match old_map.get(branch) {
            None => added.push(member.clone()),
            Some(&prev) if prev.head_sha != member.head_sha => updated.push(UpdatedMember {
                branch: branch.clone(),
                pr: member.pr.or(prev.pr),
                old_sha: prev.head_sha.clone(),
                new_sha: member.head_sha.clone(),
            }),
            Some(_) => {}
        }
    }

    let mut removed = Vec::new();
    for (&branch, &member) in &old_map {
        if !new_map.contains_key(branch) {
            removed.push(member.clone());
        }
    }

    ManifestDiff {
        base_changed: old.base_sha() != new.base_sha(),
        tree_changed: old.tree_sha() != new.tree_sha(),
        added,
        removed,
        updated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token::encode_token;
    use crate::types::RepoId;

    fn oid(seed: u8) -> Result<GitOid, Box<dyn std::error::Error>> {
        Ok(GitOid::new(format!("{seed:02x}").repeat(20))?)
    }

    #[test]
    fn pins_round_trip_and_diff_detects_added_removed_updated()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = Some(RepoId::new("acme/app")?);
        let m1 = BucketManifest::new(
            repo.clone(),
            oid(1)?,
            vec![
                ManifestMember {
                    branch: BranchName::new("feat/a")?,
                    head_sha: oid(0x10)?,
                    pr: Some(PrNumber::new(1)?),
                },
                ManifestMember {
                    branch: BranchName::new("feat/b")?,
                    head_sha: oid(0x20)?,
                    pr: Some(PrNumber::new(2)?),
                },
            ],
            Vec::new(),
            oid(0xaa)?,
        )?;
        let m2 = BucketManifest::new(
            repo,
            oid(1)?,
            vec![
                ManifestMember {
                    branch: BranchName::new("feat/b")?,
                    head_sha: oid(0x21)?,
                    pr: Some(PrNumber::new(2)?),
                },
                ManifestMember {
                    branch: BranchName::new("feat/c")?,
                    head_sha: oid(0x30)?,
                    pr: None,
                },
            ],
            Vec::new(),
            oid(0xbb)?,
        )?;

        let mut file = PinsFile::default();
        upsert_pin(&mut file, PinName::new("prod")?, encode_token(&m1)?, &m1);
        let serialized = format_pins(&file)?;
        assert_eq!(parse_pins(&serialized)?, file);

        let diff = diff_manifests(&m1, &m2);
        assert!(!diff.base_changed);
        assert!(diff.tree_changed);
        assert_eq!(diff.removed.len(), 1);
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.updated.len(), 1);
        Ok(())
    }
}
