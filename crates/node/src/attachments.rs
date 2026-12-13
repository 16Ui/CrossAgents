//! Transfer immutable blobs before dispatch. Empty paths on the wire mean a cache lookup.
//! Legacy senders and the built-in node still supply paths on a shared filesystem.
use crate::{Op, WirePrompt, WireReply};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use crossagents_core::{CoreError, Prompt, attachment::ext_for};
use sha2::{Digest, Sha256};
use std::{future::Future, path::Path};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    sync::OnceCell,
};

const CHUNK: usize = 512 * 1024;
const MAX_BYTES: u64 = 25 * 1024 * 1024;

fn failure(e: impl std::fmt::Display) -> CoreError {
    CoreError::Agent(format!("attachment transfer: {e}"))
}

fn check(id: &str, size: u64) -> Result<(), CoreError> {
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) || size > MAX_BYTES {
        return Err(failure("invalid hash or size"));
    }
    Ok(())
}

pub(super) async fn upload<F: Future<Output = Result<WireReply, CoreError>>>(
    prompt: &mut WirePrompt,
    call: impl Fn(Op) -> F,
    session: &str,
) -> Result<(), CoreError> {
    for file in &mut prompt.attachments {
        let started = std::time::Instant::now();
        check(&file.id, file.size)?;
        let request = |offset, data| Op::Attachment {
            session: session.into(),
            id: file.id.clone(),
            size: file.size,
            offset,
            data,
        };
        let WireReply::Attachment { cached } = call(request(0, None)).await? else {
            return Err(failure("node does not support file transfer"));
        };
        if !cached {
            let mut src = fs::File::open(&file.path).await.map_err(failure)?;
            if src.metadata().await.map_err(failure)?.len() != file.size {
                return Err(failure("source size changed"));
            }
            let mut buf = vec![0; CHUNK];
            let mut offset = 0;
            loop {
                let len = (file.size - offset).min(CHUNK as u64) as usize;
                src.read_exact(&mut buf[..len]).await.map_err(failure)?;
                let data = STANDARD.encode(&buf[..len]);
                let reply = call(request(offset, Some(data))).await?;
                if matches!(reply, WireReply::Attachment { cached: true }) {
                    break;
                }
                offset += len as u64;
                if offset >= file.size || !matches!(reply, WireReply::Attachment { .. }) {
                    return Err(failure("node did not confirm the file"));
                }
            }
        }
        tracing::debug!(
            cached,
            bytes = file.size,
            elapsed_ms = started.elapsed().as_millis(),
            "attachment transfer"
        );
        file.path.clear();
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Cache(OnceCell<tempfile::TempDir>);

impl Cache {
    async fn dir(&self) -> Result<&Path, CoreError> {
        Ok(self
            .0
            .get_or_try_init(|| async { tempfile::tempdir().map_err(failure) })
            .await?
            .path())
    }

    async fn valid(path: &Path, id: &str, size: u64) -> bool {
        if !fs::metadata(path).await.is_ok_and(|m| m.len() == size) {
            return false;
        }
        let Ok(mut reader) = fs::File::open(path).await else {
            return false;
        };
        let mut hash = Sha256::new();
        let mut buf = vec![0u8; 65536];
        while let Ok(n) = reader.read(&mut buf).await {
            if n == 0 {
                return format!("{:x}", hash.finalize()) == id;
            }
            hash.update(&buf[..n]);
        }
        false
    }

    pub(super) async fn discard(&self, session: &str) {
        let Some(dir) = self.0.get() else {
            return;
        };
        let Ok(mut entries) = fs::read_dir(dir.path()).await else {
            return;
        };
        while let Ok(Some(item)) = entries.next_entry().await {
            if item
                .file_name()
                .to_string_lossy()
                .ends_with(&format!(".{session}.part"))
            {
                let _ = fs::remove_file(item.path()).await;
            }
        }
    }

    // Sweep on cache misses. Keep a grace period for files in use by drivers.
    async fn prune(dir: &Path) -> Result<(), CoreError> {
        let mut entries = fs::read_dir(dir).await.map_err(failure)?;
        let mut files = vec![];
        let mut total = 0;
        while let Ok(Some(item)) = entries.next_entry().await {
            let Ok(meta) = item.metadata().await else {
                continue;
            };
            let Some(age) = meta.modified().ok().and_then(|t| t.elapsed().ok()) else {
                continue;
            };
            files.push((age.as_secs(), meta.len(), item.path()));
            total += meta.len();
        }
        files.sort_unstable();
        for (age, len, path) in files.into_iter().rev() {
            let part = path.extension().is_some_and(|ext| ext == "part");
            if (age > 86400 || (part && age > 600) || (age > 3600 && total > 512 * 1024 * 1024))
                && fs::remove_file(path).await.is_ok()
            {
                total -= len;
            }
        }
        if total > 1024 * 1024 * 1024 {
            return Err(failure("node attachment cache full"));
        }
        Ok(())
    }

    pub(super) async fn receive(
        &self,
        session: &str,
        id: &str,
        size: u64,
        offset: u64,
        data: Option<String>,
    ) -> Result<bool, CoreError> {
        check(id, size)?;
        let dir = self.dir().await?;
        let path = dir.join(id);
        let Some(data) = data else {
            // Blobs are private and verified before publication. Drivers only see copies.
            let hit = fs::metadata(&path).await.is_ok_and(|m| m.len() == size);
            if !hit {
                Self::prune(dir).await?;
            }
            return Ok(hit);
        };
        let bytes = STANDARD.decode(data).map_err(failure)?;
        if bytes.len() > CHUNK || offset > size || bytes.len() as u64 > size - offset {
            return Err(failure("invalid chunk"));
        }
        // Session handles are allocated locally by NodeService.
        let partial = dir.join(format!("{id}.{session}.part"));
        let mut dst = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(offset == 0)
            .append(offset != 0)
            .open(&partial)
            .await
            .map_err(failure)?;
        if dst.metadata().await.map_err(failure)?.len() != offset {
            return Err(failure("unexpected chunk offset"));
        }
        dst.write_all(&bytes).await.map_err(failure)?;
        dst.flush().await.map_err(failure)?;
        drop(dst);
        if offset + bytes.len() as u64 != size {
            return Ok(false);
        }
        if !Self::valid(&partial, id, size).await {
            let _ = fs::remove_file(&partial).await;
            return Err(failure("checksum mismatch"));
        }
        Self::publish(&partial, &path, id, size).await?;
        Ok(true)
    }

    // Another session may have completed the same hash first. Never expose
    // a half-copied file to a driver already reading that cache entry.
    async fn publish(tmp: &Path, dest: &Path, id: &str, size: u64) -> Result<(), CoreError> {
        if let Err(err) = fs::rename(tmp, dest).await {
            if !Self::valid(dest, id, size).await {
                return Err(failure(err));
            }
            let _ = fs::remove_file(tmp).await;
        }
        Ok(())
    }

    pub(super) async fn localize(&self, wire: WirePrompt) -> Result<Prompt, CoreError> {
        let mut prompt: Prompt = wire.into();
        for file in &mut prompt.attachments {
            if !file.path.as_os_str().is_empty() {
                continue;
            }
            check(&file.id, file.size)?;
            let blob = self.dir().await?.join(&file.id);
            if !fs::metadata(&blob)
                .await
                .is_ok_and(|m| m.len() == file.size)
            {
                return Err(failure("missing cached file"));
            }
            let path = blob.with_extension(ext_for(&file.mime, &file.name));
            if !Self::valid(&path, &file.id, file.size).await {
                let tmp = tempfile::NamedTempFile::new_in(self.dir().await?)
                    .map_err(failure)?
                    .into_temp_path();
                fs::copy(&blob, &tmp).await.map_err(failure)?;
                Self::publish(&tmp, &path, &file.id, file.size).await?;
            }
            if file.mime == "text/markdown"
                || file.mime == crossagents_core::attachment::SESSION_SNAPSHOT
            {
                prompt.text = prompt.text.replace(
                    &format!("snapshot_file: attachment:{}", file.id),
                    &format!("snapshot_file: {}", path.display()),
                );
            }
            file.path = path;
        }
        prompt
            .attachments
            .retain(|f| f.mime != crossagents_core::attachment::SESSION_SNAPSHOT);
        Ok(prompt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossagents_core::Attachment;

    #[tokio::test]
    async fn cancelled_partial_is_discarded_by_session() {
        let cache = Cache::default();
        for session in ["s1", "s2"] {
            assert!(
                !cache
                    .receive(session, &"a".repeat(64), 2, 0, Some(STANDARD.encode([0])))
                    .await
                    .unwrap()
            );
        }
        cache.discard("s1").await;
        let dir = cache.dir().await.unwrap();
        assert!(!dir.join(format!("{}.s1.part", "a".repeat(64))).exists());
        assert!(dir.join(format!("{}.s2.part", "a".repeat(64))).exists());
    }

    #[tokio::test]
    async fn transfers_chunks_reuses_verified_cache_and_rewrites_snapshots() {
        let cache = Cache::default();
        let dir = tempfile::tempdir().unwrap();
        for (mime, ext) in [
            ("image/png", "png"),
            ("text/markdown", "md"),
            ("application/pdf", "pdf"),
        ] {
            let bytes = mime
                .as_bytes()
                .iter()
                .copied()
                .cycle()
                .take(CHUNK + 7)
                .collect::<Vec<_>>();
            let id = format!("{:x}", Sha256::digest(&bytes));
            let path = dir.path().join(ext);
            fs::write(&path, &bytes).await.unwrap();
            let prompt = Prompt {
                text: format!("snapshot_file: attachment:{id}"),
                attachments: vec![Attachment {
                    name: format!("test.{ext}"),
                    mime: mime.into(),
                    size: bytes.len() as u64,
                    id: id.clone(),
                    path: path.clone(),
                }],
            };
            let send = |op| async {
                let Op::Attachment {
                    session,
                    id,
                    size,
                    offset,
                    data,
                } = op
                else {
                    unreachable!()
                };
                Ok(WireReply::Attachment {
                    cached: cache.receive(&session, &id, size, offset, data).await?,
                })
            };
            let mut missing = WirePrompt::from(&prompt);
            missing.attachments[0].path = dir.path().join("missing");
            assert!(upload(&mut missing, send, "s1").await.is_err());
            for _ in 0..2 {
                let mut wire = WirePrompt::from(&prompt);
                upload(&mut wire, send, "s1").await.unwrap();
                let local = cache.localize(wire).await.unwrap();
                let p = &local.attachments[0].path;
                assert_ne!(p, &path);
                assert_eq!(p.extension().unwrap(), ext);
                assert_eq!(fs::read(p).await.unwrap(), bytes);
                if ext == "md" {
                    assert!(local.text.contains(&p.display().to_string()));
                }
                let _ = fs::remove_file(&path).await;
            }
        }
        assert!(
            cache
                .receive("s1", &"0".repeat(64), 1, 0, Some(STANDARD.encode([1])))
                .await
                .is_err()
        );
        assert!(cache.receive("s1", "../x", 1, 0, None).await.is_err());
    }
}
