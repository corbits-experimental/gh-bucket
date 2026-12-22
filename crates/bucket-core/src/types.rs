use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroU64;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use crate::dag;

/// Validation failures for core domain identifiers and manifests.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ValidationError {
    #[error("PR number must be a positive integer (>= 1)")]
    InvalidPrNumber,

    #[error("invalid Git object ID '{0}': expected 40 hexadecimal characters")]
    InvalidGitOid(String),

    #[error(
        "invalid branch name '{0}': must be a safe Git ref name without whitespace, control chars, or flag prefix"
    )]
    InvalidBranchName(String),

    #[error(
        "invalid remote name '{0}': must be a safe Git remote identifier without whitespace, control chars, or flag prefix"
    )]
    InvalidRemoteName(String),

    #[error("invalid repository identifier '{0}': expected 'owner/repo' or 'group/sub/repo'")]
    InvalidRepoId(String),

    #[error("invalid bucket token: {0}")]
    InvalidBucketToken(String),

    #[error("invalid pin name '{0}': expected 1..=64 safe identifier characters")]
    InvalidPinName(String),

    #[error("invalid manifest: {0}")]
    InvalidManifest(String),
}

/// Positive forge pull/merge request number (optional metadata).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct PrNumber(NonZeroU64);

/// Canonical 40-character lowercase hexadecimal Git object ID (SHA-1).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct GitOid(String);

/// Safe Git branch reference name (supports valid UTF-8 Git refs).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct BranchName(String);

/// Safe Git remote name (for example `origin` or `upstream`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct RemoteName(String);

/// Forge-agnostic repository path in `owner/repo` or nested `group/sub/repo` form.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct RepoId(String);

/// Encoded `gb1_...` bucket token string.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct BucketToken(String);

/// Validated name for an entry in a pins catalog file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct PinName(String);

/// Input candidate branch or PR specification for folding a new bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberSpec {
    pub branch: BranchName,
    pub head_sha: GitOid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<BranchName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<PrNumber>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub is_draft: bool,
}

/// Canonical member stored inside a bucket manifest.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ManifestMember {
    pub branch: BranchName,
    pub head_sha: GitOid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<PrNumber>,
}

/// Directed mini-stack dependency: `member` must be applied after `after`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct StackEdge {
    pub after: BranchName,
    pub member: BranchName,
}

/// Canonical, self-contained description of a clean combined bucket.
///
/// Fields are encapsulated behind getters so manifest invariants cannot be
/// broken after construction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BucketManifest {
    version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repo: Option<RepoId>,
    base_sha: GitOid,
    members: Vec<ManifestMember>,
    edges: Vec<StackEdge>,
    tree_sha: GitOid,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBucketManifest {
    version: u8,
    #[serde(default)]
    repo: Option<RepoId>,
    base_sha: GitOid,
    members: Vec<ManifestMember>,
    #[serde(default)]
    edges: Vec<StackEdge>,
    tree_sha: GitOid,
}

/// Root cause partner attributed for a conflicting member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ConflictPartner {
    Base(String),
    Member(BranchName),
    MultiWay(Vec<BranchName>),
}

/// Pairwise or anchor conflict attribution linking a partner to exact files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollisionAttribution {
    pub partner: ConflictPartner,
    pub files: Vec<String>,
}

/// Excluded member that conflicted during folding, with root-cause attribution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictReport {
    pub branch: BranchName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<PrNumber>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub files: Vec<String>,
    pub attributions: Vec<CollisionAttribution>,
}

/// Stacked member skipped because an ancestor conflicted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedDependent {
    pub branch: BranchName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<PrNumber>,
    pub blocked_by: BranchName,
}

/// Forward vs reverse topological fold comparison proving order independence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderProof {
    pub forward_order: Vec<BranchName>,
    pub forward_tree_sha: GitOid,
    pub reverse_order: Vec<BranchName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverse_tree_sha: Option<GitOid>,
    pub identical: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Full outcome of folding candidate members into a clean bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldOutcome {
    pub manifest: BucketManifest,
    pub commit_sha: GitOid,
    pub all_detected_edges: Vec<StackEdge>,
    pub conflicts: Vec<ConflictReport>,
    pub skipped_dependents: Vec<SkippedDependent>,
    pub order_proof: OrderProof,
}

/// Single named bucket pin stored in a pins catalog file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinEntry {
    pub token: BucketToken,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoId>,
    pub base_sha: GitOid,
    pub tree_sha: GitOid,
    pub member_count: usize,
}

/// Versioned pin catalog persisted as JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinsFile {
    pub version: u8,
    pub pins: BTreeMap<PinName, PinEntry>,
}

/// Wire schema version for `BucketManifest`.
pub const MANIFEST_VERSION: u8 = 1;

/// Wire schema version for `PinsFile`.
pub const PINS_VERSION: u8 = 1;

/// Canonical prefix identifying version 1 unified bucket tokens.
pub const TOKEN_PREFIX: &str = "gb1_";

/// Maximum accepted raw token character length before base64url decoding.
pub const MAX_TOKEN_CHARS: usize = 512 * 1024;

const GIT_OID_HEX_LEN: usize = 40;
const GIT_OID_SHORT_LEN: usize = 10;
const MAX_PIN_NAME_LEN: usize = 64;

impl PrNumber {
    /// Creates a validated PR number.
    ///
    /// # Errors
    /// Returns [`ValidationError::InvalidPrNumber`] if `value == 0`.
    pub fn new(value: u64) -> Result<Self, ValidationError> {
        NonZeroU64::new(value)
            .map(Self)
            .ok_or(ValidationError::InvalidPrNumber)
    }

    /// Returns the underlying integer value.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Display for PrNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for PrNumber {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let stripped = s.strip_prefix('#').unwrap_or(s);
        let parsed = stripped
            .parse::<u64>()
            .map_err(|_| ValidationError::InvalidPrNumber)?;
        Self::new(parsed)
    }
}

impl<'de> Deserialize<'de> for PrNumber {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = u64::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

impl GitOid {
    /// Validates and normalizes a 40-character hexadecimal Git SHA-1.
    ///
    /// # Errors
    /// Returns [`ValidationError::InvalidGitOid`] if `value` is not 40 ASCII hex characters.
    pub fn new(value: impl AsRef<str>) -> Result<Self, ValidationError> {
        let raw = value.as_ref().trim();
        if raw.len() != GIT_OID_HEX_LEN || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ValidationError::InvalidGitOid(raw.to_string()));
        }
        Ok(Self(raw.to_ascii_lowercase()))
    }

    /// Returns the full 40-character lowercase hex string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns an abbreviated 10-character prefix for display.
    #[must_use]
    pub fn short(&self) -> &str {
        self.0.get(..GIT_OID_SHORT_LEN).unwrap_or(&self.0)
    }
}

impl fmt::Display for GitOid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for GitOid {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for GitOid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

impl BranchName {
    /// Validates a Git branch name (allowing valid UTF-8) and rejects unsafe ref syntax or flag injection.
    ///
    /// # Errors
    /// Returns [`ValidationError::InvalidBranchName`] if the branch name violates Git ref rules.
    pub fn new(value: impl AsRef<str>) -> Result<Self, ValidationError> {
        let raw = value.as_ref();
        if !is_valid_branch_name(raw) {
            return Err(ValidationError::InvalidBranchName(raw.to_string()));
        }
        Ok(Self(raw.to_string()))
    }

    /// Returns the branch name as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BranchName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for BranchName {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for BranchName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

impl RemoteName {
    /// Validates a Git remote name and rejects flag injection, whitespace, and control characters.
    ///
    /// # Errors
    /// Returns [`ValidationError::InvalidRemoteName`] if the remote name is unsafe.
    pub fn new(value: impl AsRef<str>) -> Result<Self, ValidationError> {
        let raw = value.as_ref();
        if !is_valid_remote_name(raw) {
            return Err(ValidationError::InvalidRemoteName(raw.to_string()));
        }
        Ok(Self(raw.to_string()))
    }

    /// Returns the remote name as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RemoteName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for RemoteName {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for RemoteName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

impl RepoId {
    /// Validates a repository identifier (`owner/repo` or nested `group/sub/repo`).
    ///
    /// # Errors
    /// Returns [`ValidationError::InvalidRepoId`] if `value` does not have at least two valid segments.
    pub fn new(value: impl AsRef<str>) -> Result<Self, ValidationError> {
        let raw = value.as_ref().trim();
        let parts: Vec<&str> = raw.split('/').collect();
        if parts.len() < 2 || !parts.iter().all(|part| is_valid_repo_segment(part)) {
            return Err(ValidationError::InvalidRepoId(raw.to_string()));
        }
        Ok(Self(raw.to_string()))
    }

    /// Returns the repository identifier as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the top-level owner or group segment.
    #[must_use]
    pub fn owner(&self) -> &str {
        self.0.split('/').next().unwrap_or(&self.0)
    }
}

impl fmt::Display for RepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for RepoId {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for RepoId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

impl BucketToken {
    /// Validates the syntactic envelope and length cap of a `gb1_...` token.
    ///
    /// # Errors
    /// Returns [`ValidationError::InvalidBucketToken`] if the prefix, length, or base64url alphabet is invalid.
    pub fn new(value: impl AsRef<str>) -> Result<Self, ValidationError> {
        let raw = value.as_ref().trim();
        if raw.len() > MAX_TOKEN_CHARS {
            return Err(ValidationError::InvalidBucketToken(format!(
                "token length {} exceeds safety limit of {MAX_TOKEN_CHARS} chars",
                raw.len()
            )));
        }
        let body = raw.strip_prefix(TOKEN_PREFIX).ok_or_else(|| {
            ValidationError::InvalidBucketToken(format!("expected '{TOKEN_PREFIX}' prefix"))
        })?;
        if body.is_empty() {
            return Err(ValidationError::InvalidBucketToken(
                "empty token payload".to_string(),
            ));
        }
        if !body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(ValidationError::InvalidBucketToken(
                "payload contains non-base64url characters".to_string(),
            ));
        }
        Ok(Self(raw.to_string()))
    }

    /// Returns the full token string including its prefix.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the base64url payload after the token prefix.
    #[must_use]
    pub fn payload(&self) -> &str {
        self.0.strip_prefix(TOKEN_PREFIX).unwrap_or(&self.0)
    }

    /// Returns the character length of the full token.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns whether the token string is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Display for BucketToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for BucketToken {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for BucketToken {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

impl PinName {
    /// Validates a pin name for a pins catalog file.
    ///
    /// # Errors
    /// Returns [`ValidationError::InvalidPinName`] if empty, too long, or contains unsafe characters.
    pub fn new(value: impl AsRef<str>) -> Result<Self, ValidationError> {
        let raw = value.as_ref().trim();
        if raw.is_empty()
            || raw.len() > MAX_PIN_NAME_LEN
            || raw.starts_with('-')
            || raw.starts_with('.')
            || raw.contains("..")
            || !raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
        {
            return Err(ValidationError::InvalidPinName(raw.to_string()));
        }
        Ok(Self(raw.to_string()))
    }

    /// Returns the pin name as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PinName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for PinName {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for PinName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

impl BucketManifest {
    /// Constructs and canonicalizes a validated [`BucketManifest`].
    ///
    /// # Errors
    /// Returns [`ValidationError::InvalidManifest`] if duplicate branches, duplicate PR numbers,
    /// dangling edges, self-edges, duplicate edges, or dependency cycles are present.
    pub fn new(
        repo: Option<RepoId>,
        base_sha: GitOid,
        mut members: Vec<ManifestMember>,
        mut edges: Vec<StackEdge>,
        tree_sha: GitOid,
    ) -> Result<Self, ValidationError> {
        members.sort_by(|a, b| a.branch.cmp(&b.branch));
        let mut seen_branches = BTreeSet::new();
        let mut seen_prs = BTreeSet::new();
        for member in &members {
            if !seen_branches.insert(member.branch.clone()) {
                return Err(ValidationError::InvalidManifest(format!(
                    "duplicate branch '{}' in manifest",
                    member.branch
                )));
            }
            if let Some(pr) = member.pr
                && !seen_prs.insert(pr)
            {
                return Err(ValidationError::InvalidManifest(format!(
                    "duplicate PR #{pr} in manifest"
                )));
            }
        }

        edges.sort_by(|a, b| a.after.cmp(&b.after).then_with(|| a.member.cmp(&b.member)));
        let mut seen_edges = BTreeSet::new();
        for edge in &edges {
            if edge.after == edge.member {
                return Err(ValidationError::InvalidManifest(format!(
                    "self-dependency on branch '{}'",
                    edge.member
                )));
            }
            if !seen_branches.contains(&edge.after) || !seen_branches.contains(&edge.member) {
                return Err(ValidationError::InvalidManifest(format!(
                    "edge '{}' -> '{}' references a branch not in the bucket",
                    edge.after, edge.member
                )));
            }
            if !seen_edges.insert(edge.clone()) {
                return Err(ValidationError::InvalidManifest(format!(
                    "duplicate edge '{}' -> '{}'",
                    edge.after, edge.member
                )));
            }
        }

        let branch_ids: Vec<BranchName> = members.iter().map(|m| m.branch.clone()).collect();
        dag::validate_acyclic(&branch_ids, &edges)
            .map_err(|err| ValidationError::InvalidManifest(err.to_string()))?;

        Ok(Self {
            version: MANIFEST_VERSION,
            repo,
            base_sha,
            members,
            edges,
            tree_sha,
        })
    }

    /// Returns the manifest schema version.
    #[must_use]
    pub const fn version(&self) -> u8 {
        self.version
    }

    /// Returns the optional repository identifier (`None` for offline repos).
    #[must_use]
    pub const fn repo(&self) -> Option<&RepoId> {
        self.repo.as_ref()
    }

    /// Returns the base commit SHA.
    #[must_use]
    pub const fn base_sha(&self) -> &GitOid {
        &self.base_sha
    }

    /// Returns the canonically sorted members slice.
    #[must_use]
    pub fn members(&self) -> &[ManifestMember] {
        &self.members
    }

    /// Returns the canonically sorted mini-stack edges slice.
    #[must_use]
    pub fn edges(&self) -> &[StackEdge] {
        &self.edges
    }

    /// Returns the expected combined tree SHA.
    #[must_use]
    pub const fn tree_sha(&self) -> &GitOid {
        &self.tree_sha
    }

    /// Returns the sorted list of member branch names.
    #[must_use]
    pub fn member_branches(&self) -> Vec<BranchName> {
        self.members.iter().map(|m| m.branch.clone()).collect()
    }

    /// Finds a member by branch name.
    #[must_use]
    pub fn find_member(&self, branch: &BranchName) -> Option<&ManifestMember> {
        self.members.iter().find(|m| &m.branch == branch)
    }

    /// Finds a member by optional PR number metadata.
    #[must_use]
    pub fn find_member_by_pr(&self, pr: PrNumber) -> Option<&ManifestMember> {
        self.members.iter().find(|m| m.pr == Some(pr))
    }
}

impl<'de> Deserialize<'de> for BucketManifest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawBucketManifest::deserialize(deserializer)?;
        if raw.version != MANIFEST_VERSION {
            return Err(serde::de::Error::custom(format!(
                "unsupported manifest version {} (expected {MANIFEST_VERSION})",
                raw.version
            )));
        }
        Self::new(raw.repo, raw.base_sha, raw.members, raw.edges, raw.tree_sha)
            .map_err(serde::de::Error::custom)
    }
}

impl Default for PinsFile {
    fn default() -> Self {
        Self {
            version: PINS_VERSION,
            pins: BTreeMap::new(),
        }
    }
}

fn is_valid_branch_name(raw: &str) -> bool {
    if raw.is_empty()
        || raw == "@"
        || raw.starts_with('-')
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.starts_with('.')
        || raw.ends_with('.')
        || raw.contains("//")
        || raw.contains("..")
        || raw.contains("@{")
    {
        return false;
    }

    for segment in raw.split('/') {
        let has_lock_ext = segment
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("lock"));
        if segment.is_empty() || segment.starts_with('.') || has_lock_ext {
            return false;
        }
    }

    raw.chars().all(|ch| {
        !ch.is_control()
            && !ch.is_whitespace()
            && !matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    })
}

fn is_valid_remote_name(raw: &str) -> bool {
    if raw.is_empty()
        || raw.starts_with('-')
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains("//")
        || raw.contains("..")
        || raw.contains("@{")
    {
        return false;
    }

    raw.chars().all(|ch| {
        !ch.is_control()
            && !ch.is_whitespace()
            && !matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    })
}

fn is_valid_repo_segment(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && !part.starts_with('-')
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newtypes_reject_invalid_inputs_and_support_utf8_and_nested_repos()
    -> Result<(), Box<dyn std::error::Error>> {
        assert!(PrNumber::new(0).is_err());
        assert_eq!(PrNumber::new(42)?.get(), 42);

        let oid = GitOid::new("ABCDEF0123456789abcdef0123456789ABCDEF01")?;
        assert_eq!(oid.as_str(), "abcdef0123456789abcdef0123456789abcdef01");
        assert_eq!(oid.short(), "abcdef0123");
        assert!(GitOid::new("not-a-sha").is_err());

        assert!(BranchName::new("feat/pointer-cursors").is_ok());
        assert!(BranchName::new("feat/café-日本語").is_ok());
        assert!(BranchName::new("--upload-pack=evil").is_err());
        assert!(BranchName::new("bad..ref").is_err());
        assert!(BranchName::new("has space").is_err());
        assert!(BranchName::new("bad\0nul").is_err());
        assert!(BranchName::new("bad\x1bctrl").is_err());

        assert!(RemoteName::new("origin").is_ok());
        assert!(RemoteName::new("team/upstream").is_ok());
        assert!(RemoteName::new("").is_err());
        assert!(RemoteName::new("--upload-pack=evil").is_err());
        assert!(RemoteName::new("has space").is_err());
        assert!(RemoteName::new("bad\0remote").is_err());

        assert!(RepoId::new("acme/app").is_ok());
        assert!(RepoId::new("group/sub/app").is_ok());
        assert_eq!(RepoId::new("group/sub/app")?.owner(), "group");
        assert!(RepoId::new("no-slash").is_err());
        assert!(RepoId::new("a//b").is_err());
        assert!(RepoId::new("../escape").is_err());

        assert!(BucketToken::new("gb1_abcDEF09-_").is_ok());
        assert!(BucketToken::new("wrong_abc").is_err());
        assert!(BucketToken::new("gb1_bad+char=").is_err());
        Ok(())
    }
}
