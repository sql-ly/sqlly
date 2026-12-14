//! Chunked snapshot reassembly and SHA-256 verification (Spec §§6.2–6.3).
//!
//! Large documents exceed the 1 MiB realtime frame bound and travel as
//! paginated [`wire::SnapshotPage`] messages carrying [`wire::SnapshotChunk`]
//! slices. [`SnapshotAssembler`] buffers incoming pages in bounded memory,
//! verifies chunk indices, revision consistency, and final SHA-256 digest,
//! and outputs a single verified [`wire::SnapshotResponse`] ready to pass
//! directly into [`crate::DiagramSession::apply_snapshot`].

use std::collections::BTreeMap;

use sqlly_diagram_protocol::wire;
use sqlly_diagram_protocol::wire::snapshot_response::Payload;

use crate::error::ClientError;
use crate::session::sha256;

/// Default upper bound on a reassembled snapshot payload: 64 MiB.
pub const DEFAULT_MAX_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;

/// Progress returned by [`SnapshotAssembler::push_response`] /
/// [`SnapshotAssembler::push_page`].
#[derive(Clone, Debug, PartialEq)]
pub enum SnapshotAssemblyStatus {
    /// More pages are required before the snapshot can be verified and applied.
    InProgress {
        /// Number of distinct chunks received so far.
        received_chunks: u32,
        /// Total chunks declared by the snapshot stream.
        total_chunks: u32,
        /// Continuation token for the next `SnapshotRequest`, if any.
        next_page_token: Option<Vec<u8>>,
    },
    /// Every chunk arrived and the reassembled payload matched the SHA-256
    /// digest. Pass the returned response to
    /// [`crate::DiagramSession::apply_snapshot`].
    Complete(wire::SnapshotResponse),
}

/// Stateful reassembler for paginated [`wire::SnapshotPage`] snapshots.
#[derive(Clone, Debug)]
pub struct SnapshotAssembler {
    max_bytes: usize,
    revision: Option<u64>,
    expected_sha256: Option<[u8; 32]>,
    expected_chunk_count: Option<u32>,
    chunks: BTreeMap<u32, Vec<u8>>,
    buffered_bytes: usize,
}

impl Default for SnapshotAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl SnapshotAssembler {
    /// Create an assembler with [`DEFAULT_MAX_SNAPSHOT_BYTES`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_bytes(DEFAULT_MAX_SNAPSHOT_BYTES)
    }

    /// Create an assembler enforcing a custom upper bound on reassembled bytes.
    #[must_use]
    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            revision: None,
            expected_sha256: None,
            expected_chunk_count: None,
            chunks: BTreeMap::new(),
            buffered_bytes: 0,
        }
    }

    /// Clear any in-progress assembly state.
    pub fn reset(&mut self) {
        self.revision = None;
        self.expected_sha256 = None;
        self.expected_chunk_count = None;
        self.chunks.clear();
        self.buffered_bytes = 0;
    }

    /// Number of buffered payload bytes held so far.
    #[must_use]
    pub fn buffered_bytes(&self) -> usize {
        self.buffered_bytes
    }

    /// Feed an owned [`wire::SnapshotResponse`] without cloning multi-megabyte
    /// document or chunk buffers.
    ///
    /// # Errors
    ///
    /// Same as [`Self::push_response`].
    pub fn push_response_owned(
        &mut self,
        response: wire::SnapshotResponse,
    ) -> Result<SnapshotAssemblyStatus, ClientError> {
        let resp_rev = response.revision;
        let resp_sha = response.sha256;
        match response.payload {
            Some(Payload::Document(bytes)) => {
                if bytes.len() > self.max_bytes {
                    return Err(ClientError::InvalidSnapshot(format!(
                        "snapshot size {} exceeds maximum {} bytes",
                        bytes.len(),
                        self.max_bytes
                    )));
                }
                let expected = parse_sha256(&resp_sha, "snapshot response")?;
                let actual = sha256(&bytes);
                if actual != expected {
                    return Err(ClientError::InvalidSnapshot(format!(
                        "snapshot hash mismatch: payload {actual:?} vs header {expected:?}"
                    )));
                }
                self.reset();
                Ok(SnapshotAssemblyStatus::Complete(wire::SnapshotResponse {
                    revision: resp_rev,
                    sha256: resp_sha,
                    payload: Some(Payload::Document(bytes)),
                }))
            }
            Some(Payload::Page(mut page)) => {
                if resp_rev != page.revision {
                    self.reset();
                    return Err(ClientError::InvalidSnapshot(format!(
                        "snapshot response revision {resp_rev} disagrees with page revision {}",
                        page.revision
                    )));
                }
                if !resp_sha.is_empty() && !page.sha256.is_empty() && resp_sha != page.sha256 {
                    self.reset();
                    return Err(ClientError::InvalidSnapshot(
                        "snapshot response sha256 disagrees with page sha256".to_owned(),
                    ));
                }
                if page.sha256.is_empty() && !resp_sha.is_empty() {
                    page.sha256 = resp_sha;
                }
                self.push_page_owned(page)
            }
            None => {
                self.reset();
                Err(ClientError::InvalidSnapshot(
                    "snapshot response carries no payload".to_owned(),
                ))
            }
        }
    }

    /// Feed one owned [`wire::SnapshotPage`], moving chunk payloads directly
    /// without cloning their bytes.
    ///
    /// # Errors
    ///
    /// See [`Self::push_response`].
    pub fn push_page_owned(
        &mut self,
        page: wire::SnapshotPage,
    ) -> Result<SnapshotAssemblyStatus, ClientError> {
        let outcome = self.push_page_owned_inner(page);
        if outcome.is_err() {
            self.reset();
        }
        outcome
    }

    fn push_page_owned_inner(
        &mut self,
        page: wire::SnapshotPage,
    ) -> Result<SnapshotAssemblyStatus, ClientError> {
        match self.revision {
            Some(expected) if expected != page.revision => {
                return Err(ClientError::InvalidSnapshot(format!(
                    "snapshot page revision {} disagrees with started revision {expected}",
                    page.revision
                )));
            }
            None => self.revision = Some(page.revision),
            Some(_) => {}
        }

        if !page.sha256.is_empty() {
            let page_hash = parse_sha256(&page.sha256, "snapshot page")?;
            match self.expected_sha256 {
                Some(existing) if existing != page_hash => {
                    return Err(ClientError::InvalidSnapshot(
                        "snapshot page sha256 changed mid-stream".to_owned(),
                    ));
                }
                None => self.expected_sha256 = Some(page_hash),
                Some(_) => {}
            }
        }

        if page.chunks.is_empty() && !page.final_page {
            return Err(ClientError::InvalidSnapshot(
                "non-final snapshot page carries no chunks".to_owned(),
            ));
        }

        for chunk in page.chunks {
            if chunk.chunk_count == 0 {
                return Err(ClientError::InvalidSnapshot(
                    "snapshot chunk declares chunk_count == 0".to_owned(),
                ));
            }
            if chunk.chunk_index >= chunk.chunk_count {
                return Err(ClientError::InvalidSnapshot(format!(
                    "snapshot chunk index {} out of range for chunk_count {}",
                    chunk.chunk_index, chunk.chunk_count
                )));
            }
            match self.expected_chunk_count {
                Some(expected) if expected != chunk.chunk_count => {
                    return Err(ClientError::InvalidSnapshot(format!(
                        "snapshot chunk_count changed from {expected} to {}",
                        chunk.chunk_count
                    )));
                }
                None => self.expected_chunk_count = Some(chunk.chunk_count),
                Some(_) => {}
            }
            if self.chunks.contains_key(&chunk.chunk_index) {
                return Err(ClientError::InvalidSnapshot(format!(
                    "duplicate snapshot chunk index {}",
                    chunk.chunk_index
                )));
            }
            let next_size = self.buffered_bytes.saturating_add(chunk.data.len());
            if next_size > self.max_bytes {
                return Err(ClientError::InvalidSnapshot(format!(
                    "reassembled snapshot exceeds maximum {} bytes",
                    self.max_bytes
                )));
            }
            self.buffered_bytes = next_size;
            self.chunks.insert(chunk.chunk_index, chunk.data);
        }

        self.finish_page(page.revision, page.final_page, page.next_page_token)
    }

    fn finish_page(
        &mut self,
        page_revision: u64,
        final_page: bool,
        next_page_token: Option<Vec<u8>>,
    ) -> Result<SnapshotAssemblyStatus, ClientError> {
        let total_chunks = self.expected_chunk_count.ok_or_else(|| {
            ClientError::InvalidSnapshot("snapshot stream contained zero chunks".to_owned())
        })?;
        let received_chunks = self.chunks.len() as u32;

        if !final_page {
            return Ok(SnapshotAssemblyStatus::InProgress {
                received_chunks,
                total_chunks,
                next_page_token,
            });
        }

        if received_chunks != total_chunks {
            return Err(ClientError::InvalidSnapshot(format!(
                "final snapshot page reached with {received_chunks}/{total_chunks} chunks"
            )));
        }

        let expected_hash = self.expected_sha256.ok_or_else(|| {
            ClientError::InvalidSnapshot(
                "final snapshot page missing 32-byte sha256 digest".to_owned(),
            )
        })?;

        let mut assembled = Vec::with_capacity(self.buffered_bytes);
        for index in 0..total_chunks {
            let data = self.chunks.get(&index).ok_or_else(|| {
                ClientError::InvalidSnapshot(format!("missing snapshot chunk index {index}"))
            })?;
            assembled.extend_from_slice(data);
        }

        let actual_hash = sha256(&assembled);
        if actual_hash != expected_hash {
            return Err(ClientError::InvalidSnapshot(format!(
                "reassembled snapshot hash mismatch: payload {actual_hash:?} vs header {expected_hash:?}"
            )));
        }

        let revision = self.revision.unwrap_or(page_revision);
        self.reset();
        Ok(SnapshotAssemblyStatus::Complete(wire::SnapshotResponse {
            revision,
            sha256: expected_hash.to_vec(),
            payload: Some(Payload::Document(assembled)),
        }))
    }

    /// Feed a [`wire::SnapshotResponse`] (either single-shot `Document` or
    /// paginated `Page`).
    ///
    /// # Errors
    ///
    /// [`ClientError::InvalidSnapshot`] on missing payload, size overflow,
    /// inconsistent revision/hash/chunk metadata, duplicate or out-of-range
    /// chunk indices, missing chunks on the final page, or SHA-256 mismatch.
    pub fn push_response(
        &mut self,
        response: &wire::SnapshotResponse,
    ) -> Result<SnapshotAssemblyStatus, ClientError> {
        match &response.payload {
            Some(Payload::Document(bytes)) => {
                if bytes.len() > self.max_bytes {
                    return Err(ClientError::InvalidSnapshot(format!(
                        "snapshot size {} exceeds maximum {} bytes",
                        bytes.len(),
                        self.max_bytes
                    )));
                }
                let expected = parse_sha256(&response.sha256, "snapshot response")?;
                let actual = sha256(bytes);
                if actual != expected {
                    return Err(ClientError::InvalidSnapshot(format!(
                        "snapshot hash mismatch: payload {actual:?} vs header {expected:?}"
                    )));
                }
                self.reset();
                Ok(SnapshotAssemblyStatus::Complete(response.clone()))
            }
            Some(Payload::Page(page)) => {
                if response.revision != page.revision {
                    self.reset();
                    return Err(ClientError::InvalidSnapshot(format!(
                        "snapshot response revision {} disagrees with page revision {}",
                        response.revision, page.revision
                    )));
                }
                if !response.sha256.is_empty()
                    && !page.sha256.is_empty()
                    && response.sha256 != page.sha256
                {
                    self.reset();
                    return Err(ClientError::InvalidSnapshot(
                        "snapshot response sha256 disagrees with page sha256".to_owned(),
                    ));
                }
                if page.sha256.is_empty() && !response.sha256.is_empty() {
                    let mut patched = page.clone();
                    patched.sha256 = response.sha256.clone();
                    self.push_page(&patched)
                } else {
                    self.push_page(page)
                }
            }
            None => {
                self.reset();
                Err(ClientError::InvalidSnapshot(
                    "snapshot response carries no payload".to_owned(),
                ))
            }
        }
    }

    /// Feed one [`wire::SnapshotPage`].
    ///
    /// # Errors
    ///
    /// See [`Self::push_response`].
    pub fn push_page(
        &mut self,
        page: &wire::SnapshotPage,
    ) -> Result<SnapshotAssemblyStatus, ClientError> {
        let outcome = self.push_page_inner(page);
        if outcome.is_err() {
            self.reset();
        }
        outcome
    }

    fn push_page_inner(
        &mut self,
        page: &wire::SnapshotPage,
    ) -> Result<SnapshotAssemblyStatus, ClientError> {
        match self.revision {
            Some(expected) if expected != page.revision => {
                return Err(ClientError::InvalidSnapshot(format!(
                    "snapshot page revision {} disagrees with started revision {expected}",
                    page.revision
                )));
            }
            None => self.revision = Some(page.revision),
            Some(_) => {}
        }

        if !page.sha256.is_empty() {
            let page_hash = parse_sha256(&page.sha256, "snapshot page")?;
            match self.expected_sha256 {
                Some(existing) if existing != page_hash => {
                    return Err(ClientError::InvalidSnapshot(
                        "snapshot page sha256 changed mid-stream".to_owned(),
                    ));
                }
                None => self.expected_sha256 = Some(page_hash),
                Some(_) => {}
            }
        }

        if page.chunks.is_empty() && !page.final_page {
            return Err(ClientError::InvalidSnapshot(
                "non-final snapshot page carries no chunks".to_owned(),
            ));
        }

        for chunk in &page.chunks {
            if chunk.chunk_count == 0 {
                return Err(ClientError::InvalidSnapshot(
                    "snapshot chunk declares chunk_count == 0".to_owned(),
                ));
            }
            if chunk.chunk_index >= chunk.chunk_count {
                return Err(ClientError::InvalidSnapshot(format!(
                    "snapshot chunk index {} out of range for chunk_count {}",
                    chunk.chunk_index, chunk.chunk_count
                )));
            }
            match self.expected_chunk_count {
                Some(expected) if expected != chunk.chunk_count => {
                    return Err(ClientError::InvalidSnapshot(format!(
                        "snapshot chunk_count changed from {expected} to {}",
                        chunk.chunk_count
                    )));
                }
                None => self.expected_chunk_count = Some(chunk.chunk_count),
                Some(_) => {}
            }
            if self.chunks.contains_key(&chunk.chunk_index) {
                return Err(ClientError::InvalidSnapshot(format!(
                    "duplicate snapshot chunk index {}",
                    chunk.chunk_index
                )));
            }
            let next_size = self.buffered_bytes.saturating_add(chunk.data.len());
            if next_size > self.max_bytes {
                return Err(ClientError::InvalidSnapshot(format!(
                    "reassembled snapshot exceeds maximum {} bytes",
                    self.max_bytes
                )));
            }
            self.buffered_bytes = next_size;
            self.chunks.insert(chunk.chunk_index, chunk.data.clone());
        }

        self.finish_page(page.revision, page.final_page, page.next_page_token.clone())
    }
}

/// Split a single-shot [`wire::SnapshotResponse`] into paginated
/// [`wire::SnapshotPage`] responses with at most `max_chunk_bytes` per chunk
/// and `chunks_per_page` chunks per page.
///
/// # Errors
///
/// [`ClientError::InvalidSnapshot`] when `snapshot` is not a single-shot
/// `Document` payload or lacks a valid 32-byte SHA-256.
pub fn chunk_snapshot(
    snapshot: &wire::SnapshotResponse,
    max_chunk_bytes: usize,
    chunks_per_page: usize,
) -> Result<Vec<wire::SnapshotResponse>, ClientError> {
    let Some(Payload::Document(bytes)) = &snapshot.payload else {
        return Err(ClientError::InvalidSnapshot(
            "expected a single-shot Document snapshot to chunk".to_owned(),
        ));
    };
    let digest = parse_sha256(&snapshot.sha256, "snapshot response")?.to_vec();
    let chunk_size = max_chunk_bytes.max(1);
    let per_page = chunks_per_page.max(1);

    let total_chunks = if bytes.is_empty() {
        1
    } else {
        bytes.len().div_ceil(chunk_size)
    };
    let total_pages = total_chunks.div_ceil(per_page);
    let mut pages = Vec::with_capacity(total_pages);
    for page_idx in 0..total_pages {
        let chunk_start = page_idx * per_page;
        let chunk_end = (chunk_start + per_page).min(total_chunks);
        let mut chunks = Vec::with_capacity(chunk_end - chunk_start);
        for chunk_idx in chunk_start..chunk_end {
            let data = if bytes.is_empty() {
                Vec::new()
            } else {
                let lo = chunk_idx * chunk_size;
                let hi = (lo + chunk_size).min(bytes.len());
                bytes[lo..hi].to_vec()
            };
            chunks.push(wire::SnapshotChunk {
                chunk_index: chunk_idx as u32,
                chunk_count: total_chunks as u32,
                data,
            });
        }
        let final_page = page_idx + 1 == total_pages;
        let next_page_token = if final_page {
            None
        } else {
            Some(((page_idx + 1) as u32).to_be_bytes().to_vec())
        };
        pages.push(wire::SnapshotResponse {
            revision: snapshot.revision,
            sha256: digest.clone(),
            payload: Some(Payload::Page(wire::SnapshotPage {
                revision: snapshot.revision,
                chunks,
                sha256: digest.clone(),
                final_page,
                next_page_token,
            })),
        });
    }
    Ok(pages)
}

fn parse_sha256(bytes: &[u8], context: &'static str) -> Result<[u8; 32], ClientError> {
    bytes.try_into().map_err(|_| {
        ClientError::InvalidSnapshot(format!(
            "{context} sha256 must be 32 bytes, got {}",
            bytes.len()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single_shot(revision: u64, data: Vec<u8>) -> wire::SnapshotResponse {
        wire::SnapshotResponse {
            revision,
            sha256: sha256(&data).to_vec(),
            payload: Some(Payload::Document(data)),
        }
    }

    #[test]
    fn reassembles_multi_page_chunks_in_order_and_out_of_order() {
        let payload: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let original = single_shot(12, payload.clone());
        let pages = chunk_snapshot(&original, 128, 3).unwrap();
        assert!(pages.len() >= 3);

        let mut assembler = SnapshotAssembler::new();
        let mut assembled = None;
        for (idx, page_resp) in pages.iter().enumerate() {
            match assembler.push_response(page_resp).unwrap() {
                SnapshotAssemblyStatus::InProgress {
                    next_page_token, ..
                } => {
                    assert!(idx + 1 < pages.len());
                    assert!(next_page_token.is_some());
                }
                SnapshotAssemblyStatus::Complete(complete) => {
                    assert_eq!(idx + 1, pages.len());
                    assembled = Some(complete);
                }
            }
        }
        assert_eq!(assembled, Some(original.clone()));

        // Out-of-order chunks inside pages still reassemble identically.
        let mut reversed_pages = pages;
        for resp in &mut reversed_pages {
            if let Some(Payload::Page(page)) = &mut resp.payload {
                page.chunks.reverse();
            }
        }
        let mut final_resp = None;
        for resp in &reversed_pages {
            if let SnapshotAssemblyStatus::Complete(done) = assembler.push_response(resp).unwrap() {
                final_resp = Some(done);
            }
        }
        assert_eq!(final_resp, Some(original));
    }

    #[test]
    fn rejects_sha256_mismatch_missing_chunks_and_oversize_payloads() {
        let payload = b"hello chunked world!".to_vec();
        let mut pages = chunk_snapshot(&single_shot(5, payload), 5, 2).unwrap();

        // Corrupt last chunk byte → SHA-256 mismatch on final page.
        if let Some(Payload::Page(page)) = &mut pages.last_mut().unwrap().payload {
            page.chunks[0].data[0] ^= 0xFF;
        }
        let mut assembler = SnapshotAssembler::new();
        let mut failed = false;
        for resp in &pages {
            if let Err(ClientError::InvalidSnapshot(msg)) = assembler.push_response(resp) {
                assert!(msg.contains("hash mismatch"));
                failed = true;
                break;
            }
        }
        assert!(failed);

        // Missing chunk on final page.
        let valid_pages = chunk_snapshot(&single_shot(5, b"abcdefghij".to_vec()), 5, 1).unwrap();
        assert_eq!(valid_pages.len(), 2);
        let err = assembler
            .push_response(&valid_pages[1])
            .expect_err("skipping first page must fail");
        assert!(matches!(err, ClientError::InvalidSnapshot(_)));

        // Oversize cap enforced before assembly completes.
        let mut tiny_assembler = SnapshotAssembler::with_max_bytes(4);
        let err = tiny_assembler
            .push_response(&valid_pages[0])
            .expect_err("exceeding max_bytes must fail");
        assert!(matches!(err, ClientError::InvalidSnapshot(_)));
    }
}
