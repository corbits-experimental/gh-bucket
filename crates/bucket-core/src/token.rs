use std::collections::BTreeMap;
use std::io::{Read, Write};

use flate2::Compression;
use flate2::bufread::DeflateDecoder;
use flate2::write::DeflateEncoder;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::types::{
    BranchName, BucketManifest, BucketToken, GitOid, MANIFEST_VERSION, MAX_TOKEN_CHARS,
    ManifestMember, PrNumber, RepoId, StackEdge, TOKEN_PREFIX, ValidationError,
};

/// Errors returned while encoding or decoding a `gb1_` bucket token.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TokenError {
    #[error(transparent)]
    Validation(#[from] ValidationError),

    #[error("token exceeds maximum length of {MAX_TOKEN_CHARS} chars")]
    TokenTooLarge,

    #[error("invalid base64url payload: {0}")]
    InvalidBase64(String),

    #[error("failed to compress token payload: {0}")]
    CompressionFailed(String),

    #[error("failed to decompress token payload: {0}")]
    DecompressionFailed(String),

    #[error("manifest JSON payload exceeds safety limit of {MAX_DECOMPRESSED_BYTES} bytes")]
    PayloadTooLarge,

    #[error("invalid manifest JSON inside token: {0}")]
    InvalidJson(String),

    #[error("unsupported manifest version {0} (expected {MANIFEST_VERSION})")]
    UnsupportedVersion(u8),

    #[error("edge index {index} out of bounds for {member_count} members")]
    EdgeIndexOutOfBounds { index: usize, member_count: usize },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum WireMember {
    WithPr(BranchName, GitOid, PrNumber),
    BranchOnly(BranchName, GitOid),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireManifest {
    v: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    r: Option<RepoId>,
    b: GitOid,
    m: Vec<WireMember>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    e: Vec<(usize, usize)>,
    t: GitOid,
}

/// Maximum decompressed JSON byte size accepted during both encode and decode.
pub const MAX_DECOMPRESSED_BYTES: usize = 256 * 1024;

const BASE64URL_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Encodes a [`BucketManifest`] into a compact, reversible `gb1_` token.
///
/// Pipeline: canonical sorted compact JSON (bounded by `MAX_DECOMPRESSED_BYTES`)
/// -> raw deflate -> unpadded base64url -> `gb1_` prefix.
///
/// # Errors
/// Returns [`TokenError`] if the manifest fails validation, exceeds size limits,
/// or compression fails.
pub fn encode_token(manifest: &BucketManifest) -> Result<BucketToken, TokenError> {
    if manifest.version() != MANIFEST_VERSION {
        return Err(TokenError::UnsupportedVersion(manifest.version()));
    }
    let canonical = BucketManifest::new(
        manifest.repo().cloned(),
        manifest.base_sha().clone(),
        manifest.members().to_vec(),
        manifest.edges().to_vec(),
        manifest.tree_sha().clone(),
    )?;

    let index_by_branch: BTreeMap<&BranchName, usize> = canonical
        .members()
        .iter()
        .enumerate()
        .map(|(idx, member)| (&member.branch, idx))
        .collect();

    let mut wire_edges = Vec::with_capacity(canonical.edges().len());
    for edge in canonical.edges() {
        let Some(&after_idx) = index_by_branch.get(&edge.after) else {
            return Err(TokenError::Validation(ValidationError::InvalidManifest(
                format!("missing edge source '{}'", edge.after),
            )));
        };
        let Some(&member_idx) = index_by_branch.get(&edge.member) else {
            return Err(TokenError::Validation(ValidationError::InvalidManifest(
                format!("missing edge target '{}'", edge.member),
            )));
        };
        wire_edges.push((after_idx, member_idx));
    }

    let wire_members = canonical
        .members()
        .iter()
        .map(|m| match m.pr {
            Some(pr) => WireMember::WithPr(m.branch.clone(), m.head_sha.clone(), pr),
            None => WireMember::BranchOnly(m.branch.clone(), m.head_sha.clone()),
        })
        .collect();

    let wire = WireManifest {
        v: canonical.version(),
        r: canonical.repo().cloned(),
        b: canonical.base_sha().clone(),
        m: wire_members,
        e: wire_edges,
        t: canonical.tree_sha().clone(),
    };

    let json = serde_json::to_vec(&wire).map_err(|err| TokenError::InvalidJson(err.to_string()))?;
    if json.len() > MAX_DECOMPRESSED_BYTES {
        return Err(TokenError::PayloadTooLarge);
    }

    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
    encoder
        .write_all(&json)
        .map_err(|err| TokenError::CompressionFailed(err.to_string()))?;
    let compressed = encoder
        .finish()
        .map_err(|err| TokenError::CompressionFailed(err.to_string()))?;

    let mut token = String::with_capacity(TOKEN_PREFIX.len() + (compressed.len() * 4).div_ceil(3));
    token.push_str(TOKEN_PREFIX);
    encode_base64url(&compressed, &mut token);
    if token.len() > MAX_TOKEN_CHARS {
        return Err(TokenError::TokenTooLarge);
    }
    Ok(BucketToken::new(token)?)
}

/// Decodes and strictly validates a `gb1_` token back into a [`BucketManifest`].
///
/// # Errors
/// Returns [`TokenError`] if the token exceeds length limits, has invalid base64url,
/// fails bounded deflate decompression, has trailing bytes, or fails manifest validation.
pub fn decode_token(token: &BucketToken) -> Result<BucketManifest, TokenError> {
    if token.len() > MAX_TOKEN_CHARS {
        return Err(TokenError::TokenTooLarge);
    }

    let compressed = decode_base64url(token.payload())?;
    let json = decompress_bounded(&compressed)?;
    let wire: WireManifest =
        serde_json::from_slice(&json).map_err(|err| TokenError::InvalidJson(err.to_string()))?;

    if wire.v != MANIFEST_VERSION {
        return Err(TokenError::UnsupportedVersion(wire.v));
    }

    let members: Vec<ManifestMember> = wire
        .m
        .into_iter()
        .map(|wm| match wm {
            WireMember::WithPr(branch, head_sha, pr) => ManifestMember {
                branch,
                head_sha,
                pr: Some(pr),
            },
            WireMember::BranchOnly(branch, head_sha) => ManifestMember {
                branch,
                head_sha,
                pr: None,
            },
        })
        .collect();

    let member_count = members.len();
    let mut edges = Vec::with_capacity(wire.e.len());
    for (after_idx, member_idx) in wire.e {
        let Some(after) = members.get(after_idx) else {
            return Err(TokenError::EdgeIndexOutOfBounds {
                index: after_idx,
                member_count,
            });
        };
        let Some(member) = members.get(member_idx) else {
            return Err(TokenError::EdgeIndexOutOfBounds {
                index: member_idx,
                member_count,
            });
        };
        edges.push(StackEdge {
            after: after.branch.clone(),
            member: member.branch.clone(),
        });
    }

    Ok(BucketManifest::new(wire.r, wire.b, members, edges, wire.t)?)
}

fn decompress_bounded(compressed: &[u8]) -> Result<Vec<u8>, TokenError> {
    let mut decoder = DeflateDecoder::new(compressed);
    let limit = u64::try_from(MAX_DECOMPRESSED_BYTES).unwrap_or(u64::MAX);
    let mut json = Vec::new();
    let mut limited = (&mut decoder).take(limit.saturating_add(1));
    limited
        .read_to_end(&mut json)
        .map_err(|err| TokenError::DecompressionFailed(err.to_string()))?;
    if json.len() > MAX_DECOMPRESSED_BYTES {
        return Err(TokenError::PayloadTooLarge);
    }

    let total_in = usize::try_from(decoder.total_in()).unwrap_or(usize::MAX);
    if total_in != compressed.len() || !decoder.get_ref().is_empty() {
        return Err(TokenError::DecompressionFailed(
            "unexpected trailing bytes after deflate stream".to_string(),
        ));
    }
    Ok(json)
}

fn encode_base64url(input: &[u8], out: &mut String) {
    let (chunks, rem) = input.as_chunks::<3>();
    for &[c0, c1, c2] in chunks {
        let n = (usize::from(c0) << 16) | (usize::from(c1) << 8) | usize::from(c2);
        push_b64(out, (n >> 18) & 0x3f);
        push_b64(out, (n >> 12) & 0x3f);
        push_b64(out, (n >> 6) & 0x3f);
        push_b64(out, n & 0x3f);
    }

    match *rem {
        [c0] => {
            let b0 = usize::from(c0);
            push_b64(out, (b0 >> 2) & 0x3f);
            push_b64(out, (b0 << 4) & 0x3f);
        }
        [c0, c1] => {
            let n = (usize::from(c0) << 8) | usize::from(c1);
            push_b64(out, (n >> 10) & 0x3f);
            push_b64(out, (n >> 4) & 0x3f);
            push_b64(out, (n << 2) & 0x3f);
        }
        _ => {}
    }
}

fn push_b64(out: &mut String, idx: usize) {
    if let Some(&ch) = BASE64URL_ALPHABET.get(idx) {
        out.push(char::from(ch));
    }
}

fn decode_base64url(input: &str) -> Result<Vec<u8>, TokenError> {
    let bytes = input.as_bytes();
    if bytes.len() % 4 == 1 {
        return Err(TokenError::InvalidBase64(
            "invalid base64url length".to_string(),
        ));
    }

    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    let (chunks, rem) = bytes.as_chunks::<4>();
    for &[c0, c1, c2, c3] in chunks {
        let v0 = decode_b64_digit(c0)?;
        let v1 = decode_b64_digit(c1)?;
        let v2 = decode_b64_digit(c2)?;
        let v3 = decode_b64_digit(c3)?;
        out.push((v0 << 2) | (v1 >> 4));
        out.push((v1 << 4) | (v2 >> 2));
        out.push((v2 << 6) | v3);
    }

    match *rem {
        [c0, c1] => {
            let v0 = decode_b64_digit(c0)?;
            let v1 = decode_b64_digit(c1)?;
            if (v1 & 0x0f) != 0 {
                return Err(TokenError::InvalidBase64(
                    "non-zero trailing bits in base64url quantum".to_string(),
                ));
            }
            out.push((v0 << 2) | (v1 >> 4));
        }
        [c0, c1, c2] => {
            let v0 = decode_b64_digit(c0)?;
            let v1 = decode_b64_digit(c1)?;
            let v2 = decode_b64_digit(c2)?;
            if (v2 & 0x03) != 0 {
                return Err(TokenError::InvalidBase64(
                    "non-zero trailing bits in base64url quantum".to_string(),
                ));
            }
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
        }
        _ => {}
    }

    Ok(out)
}

fn decode_b64_digit(byte: u8) -> Result<u8, TokenError> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'-' => Ok(62),
        b'_' => Ok(63),
        _ => Err(TokenError::InvalidBase64(format!(
            "unexpected character '{}'",
            char::from(byte)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn realistic_oid(seed: u64) -> Result<GitOid, Box<dyn std::error::Error>> {
        // SplitMix64 generates realistic high-entropy 40-hex SHAs instead of repeated bytes.
        let mut state = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut hex = String::with_capacity(40);
        for _ in 0..5 {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            let chunk = u32::try_from(z & 0xffff_ffff)?;
            let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{chunk:08x}"));
        }
        Ok(GitOid::new(hex)?)
    }

    #[test]
    fn token_round_trips_losslessly_and_compresses_22_realistic_prs()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut members = Vec::new();
        let mut edges = Vec::new();
        for idx in 0..22u64 {
            let pr = PrNumber::new(500 + idx)?;
            let branch = BranchName::new(format!("pr/fix-feature-item-{idx:02}"))?;
            members.push(ManifestMember {
                branch: branch.clone(),
                head_sha: realistic_oid(idx + 1)?,
                pr: Some(pr),
            });
            if idx > 0 {
                edges.push(StackEdge {
                    after: BranchName::new(format!("pr/fix-feature-item-{:02}", idx - 1))?,
                    member: branch,
                });
            }
        }
        let manifest = BucketManifest::new(
            Some(RepoId::new("acme/app")?),
            realistic_oid(100)?,
            members,
            edges,
            realistic_oid(200)?,
        )?;

        let uncompressed_json_len = serde_json::to_string(&manifest)?.len();
        let token = encode_token(&manifest)?;
        assert!(token.as_str().starts_with(TOKEN_PREFIX));
        assert!(
            token.len() * 2 < uncompressed_json_len,
            "expected >2x compression over verbose JSON ({uncompressed_json_len}), got {}",
            token.len()
        );

        let decoded = decode_token(&token)?;
        assert_eq!(decoded, manifest);

        // Offline branch-only manifest (repo: None, pr: None) also round-trips cleanly.
        let offline = BucketManifest::new(
            None,
            realistic_oid(300)?,
            vec![ManifestMember {
                branch: BranchName::new("feat/offline-café")?,
                head_sha: realistic_oid(301)?,
                pr: None,
            }],
            Vec::new(),
            realistic_oid(302)?,
        )?;
        let offline_tok = encode_token(&offline)?;
        assert_eq!(decode_token(&offline_tok)?, offline);
        Ok(())
    }

    #[test]
    fn decode_rejects_corrupted_cyclic_deflate_bomb_and_trailing_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        let corrupt = BucketToken::new("gb1_AAAA")?;
        assert!(decode_token(&corrupt).is_err());

        // Cyclic manifest inside valid deflate stream.
        let cyclic_json = r#"{"v":1,"r":"acme/app","b":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","m":[["a","bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"],["b","cccccccccccccccccccccccccccccccccccccccc"]],"e":[[0,1],[1,0]],"t":"dddddddddddddddddddddddddddddddddddddddd"}"#;
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
        encoder.write_all(cyclic_json.as_bytes())?;
        let compressed = encoder.finish()?;
        let mut raw = String::from(TOKEN_PREFIX);
        encode_base64url(&compressed, &mut raw);
        let token = BucketToken::new(raw)?;
        assert!(decode_token(&token).is_err());

        // Deflate bomb (> MAX_DECOMPRESSED_BYTES decompressed from tiny compressed payload).
        let bomb_payload = vec![b'a'; MAX_DECOMPRESSED_BYTES + 4096];
        let mut bomb_enc = DeflateEncoder::new(Vec::new(), Compression::best());
        bomb_enc.write_all(&bomb_payload)?;
        let bomb_compressed = bomb_enc.finish()?;
        let mut bomb_raw = String::from(TOKEN_PREFIX);
        encode_base64url(&bomb_compressed, &mut bomb_raw);
        let bomb_token = BucketToken::new(bomb_raw)?;
        assert_eq!(decode_token(&bomb_token), Err(TokenError::PayloadTooLarge));

        // Trailing bytes appended after a valid deflate stream.
        let valid = BucketManifest::new(
            Some(RepoId::new("acme/app")?),
            realistic_oid(1)?,
            Vec::new(),
            Vec::new(),
            realistic_oid(2)?,
        )?;
        let valid_tok = encode_token(&valid)?;
        let mut valid_compressed = decode_base64url(valid_tok.payload())?;
        valid_compressed.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        let mut trailing_raw = String::from(TOKEN_PREFIX);
        encode_base64url(&valid_compressed, &mut trailing_raw);
        let trailing_tok = BucketToken::new(trailing_raw)?;
        assert!(matches!(
            decode_token(&trailing_tok),
            Err(TokenError::DecompressionFailed(_))
        ));

        // Oversized raw token rejected before base64 decoding.
        let huge = format!("{TOKEN_PREFIX}{}", "A".repeat(MAX_TOKEN_CHARS));
        assert!(BucketToken::new(huge).is_err());
        Ok(())
    }
}
