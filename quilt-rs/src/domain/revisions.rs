//! Experimental registry-owned revision sequences (015.12).
//!
//! These primitives are not yet used by Dataspace sync. Integrating them
//! requires migration and GC roots for every referenced manifest. An empty
//! sequence means absent; the first revision of a nonempty sequence is a
//! known remote base. Never-published packages need a separate representation.

use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;
use quilt_uri::Namespace;
use quilt_uri::is_top_hash;

use super::RegistryStore;
use super::package_path;
use super::read_tag;
use super::write_tag;
use crate::Res;
use crate::io::storage::ByteStream;
use crate::io::storage::Storage;
use crate::io::storage::StorageExt;

/// A remote-compatible timestamp tag (Unix seconds) and its manifest hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionRef {
    pub timestamp: i64,
    pub hash: String,
}

/// Which optional, disposable cache is being accessed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevisionContextKind {
    Base,
    Latest,
}

impl RevisionContextKind {
    fn filename(self) -> &'static str {
        match self {
            Self::Base => "base.json",
            Self::Latest => "latest.json",
        }
    }
}

#[derive(Serialize, Deserialize)]
struct CachedContext {
    version: u32,
    revisions: Vec<RevisionRef>,
    context: serde_json::Value,
}

fn invalid(message: impl Into<String>) -> crate::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message.into()).into()
}

fn validate(revisions: &[RevisionRef]) -> Res {
    if revisions.iter().any(|r| r.timestamp <= 0 || !is_top_hash(&r.hash))
        || revisions.windows(2).any(|pair| pair[0].timestamp >= pair[1].timestamp)
    {
        return Err(invalid("revision tags must be positive, strictly increasing Unix seconds with valid top hashes"));
    }
    Ok(())
}

/// Allocate an ordered local timestamp, including same-second commits and
/// clock skew. Remote publication must still check for tag collisions.
///
/// # Errors
/// The timestamp range is exhausted or the supplied time is invalid.
pub fn next_revision_timestamp(last: Option<i64>, now: i64) -> Res<i64> {
    if now <= 0 {
        return Err(invalid("revision timestamp must be positive"));
    }
    match last {
        Some(last) if last >= now => last.checked_add(1).ok_or_else(|| invalid("revision timestamp exhausted")),
        _ => Ok(now),
    }
}

async fn read_sequence(storage: &(impl Storage + Sync), dir: &Path) -> Res<Vec<RevisionRef>> {
    let mut entries = match storage.read_dir(dir).await {
        Ok(entries) => entries,
        Err(err) if err.is_not_found() => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut revisions = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let timestamp = name.parse::<i64>().map_err(|_| invalid(format!("invalid revision tag {name}")))?;
        if timestamp.to_string() != name || !entry.file_type().await?.is_file() {
            return Err(invalid(format!("invalid revision tag {name}")));
        }
        let hash = read_tag(storage, &entry.path()).await?
            .ok_or_else(|| invalid(format!("missing revision tag {name}")))?;
        revisions.push(RevisionRef { timestamp, hash });
    }
    revisions.sort_by_key(|r| r.timestamp);
    validate(&revisions)?;
    if revisions.is_empty() {
        return Err(invalid(format!("empty revision directory {}", dir.display())));
    }
    Ok(revisions)
}

async fn remove_if_present(storage: &(impl Storage + Sync), path: &Path) -> Res {
    match storage.remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(err) if err.is_not_found() => Ok(()),
        Err(err) => Err(err),
    }
}

impl RegistryStore {
    /// Ordered local references, distinct from the remote latest index.
    #[must_use]
    pub fn named_package_dir(&self, namespace: &Namespace) -> PathBuf {
        package_path(&self.dir().join("named_packages"), namespace, "")
    }

    fn revision_stage(&self, namespace: &Namespace) -> PathBuf {
        package_path(&self.dir().join("revision-staging"), namespace, "")
    }

    fn revision_backup(&self, namespace: &Namespace) -> PathBuf {
        package_path(&self.dir().join("revision-backup"), namespace, "")
    }

    async fn recover_sequence_held(&self, storage: &(impl Storage + Sync), namespace: &Namespace) -> Res<Vec<RevisionRef>> {
        let dir = self.named_package_dir(namespace);
        let backup = self.revision_backup(namespace);
        let stage = self.revision_stage(namespace);
        // If the old sequence was moved aside but the new sequence did not
        // land, restore the old one. A staged sequence is never authoritative.
        if !storage.exists(&dir).await && storage.exists(&backup).await {
            // Validate before restoring; never throw away an unreadable backup.
            read_sequence(storage, &backup).await?;
            storage.rename(&backup, &dir).await?;
            if let Some(parent) = dir.parent() {
                storage.sync_dir(parent).await;
            }
            if let Some(parent) = backup.parent() {
                storage.sync_dir(parent).await;
            }
        }
        // Validate the current sequence before removing recovery state.
        let revisions = read_sequence(storage, &dir).await?;
        remove_if_present(storage, &stage).await?;
        if !revisions.is_empty() {
            remove_if_present(storage, &backup).await?;
        }
        Ok(revisions)
    }

    /// Read the local sequence under the existing package lock, recovering an
    /// interrupted directory replacement first. Do not call while holding
    /// that lock. No remote reads and no dependence on the JSON caches.
    ///
    /// # Errors
    /// A reference is malformed or local storage/recovery fails.
    pub async fn read_revision_sequence(&self, storage: &(impl Storage + Sync), namespace: &Namespace) -> Res<Vec<RevisionRef>> {
        let _held = storage.lock_exclusive(self.package_lock(namespace)).await?;
        self.recover_sequence_held(storage, namespace).await
    }

    /// Replace a known-base sequence, only if it still matches the caller's
    /// snapshot. The caller must have reconciled the changes and made their
    /// manifests and objects durable. This does not publish anything to S3.
    ///
    /// The two directory renames are recoverable under the package lock;
    /// the backup is not a disposable transaction cache. The new directory
    /// landing is the local commit point. Existing sync/GC must be migrated
    /// before this is used for live package state.
    ///
    /// # Errors
    /// A snapshot changed, the sequence is invalid, a manifest is missing,
    /// or local storage fails. After an uncertain result, read the sequence.
    pub async fn replace_revision_sequence(&self, storage: &(impl Storage + Sync), namespace: &Namespace, expected: &[RevisionRef], next: &[RevisionRef]) -> Res {
        validate(next)?;
        if next.is_empty() {
            return Err(invalid("replacement must contain a known base"));
        }
        let _held = storage.lock_exclusive(self.package_lock(namespace)).await?;
        let current = self.recover_sequence_held(storage, namespace).await?;
        if current != expected {
            return Err(invalid("local revision sequence changed"));
        }
        for revision in next {
            if !storage.is_file(self.cached_manifest(&revision.hash)).await {
                return Err(invalid(format!("missing manifest {}", revision.hash)));
            }
        }
        let dir = self.named_package_dir(namespace);
        let stage = self.revision_stage(namespace);
        let backup = self.revision_backup(namespace);
        for path in [&dir, &stage, &backup] {
            if let Some(parent) = path.parent() {
                storage.create_dir_all(parent).await?;
                for ancestor in parent.ancestors().take_while(|path| path.starts_with(self.dir())) {
                    storage.sync_dir(ancestor).await;
                }
            }
        }
        storage.create_dir_all(&stage).await?;
        for revision in next {
            write_tag(storage, self.dir(), &stage.join(revision.timestamp.to_string()), &revision.hash).await?;
        }
        storage.sync_dir(&stage).await;
        if let Some(parent) = stage.parent() {
            storage.sync_dir(parent).await;
        }
        if !current.is_empty() {
            storage.rename(&dir, &backup).await?;
            if let Some(parent) = backup.parent() {
                storage.sync_dir(parent).await;
            }
            if let Some(parent) = dir.parent() {
                storage.sync_dir(parent).await;
            }
        }
        storage.rename(&stage, &dir).await?;
        if let Some(parent) = dir.parent() {
            storage.sync_dir(parent).await;
        }
        if let Some(parent) = stage.parent() {
            storage.sync_dir(parent).await;
        }
        remove_if_present(storage, &backup).await?;
        if let Some(parent) = backup.parent() {
            storage.sync_dir(parent).await;
        }
        Ok(())
    }

    /// Read a recognized cache only if it matches the durable local sequence.
    /// The returned observations do not establish current remote state.
    ///
    /// # Errors
    /// Local storage/recovery fails. Missing, invalid or stale JSON is a miss.
    pub async fn read_revision_context(&self, storage: &(impl Storage + Sync), namespace: &Namespace, kind: RevisionContextKind) -> Res<Option<serde_json::Value>> {
        let _held = storage.lock_exclusive(self.package_lock(namespace)).await?;
        let revisions = self.recover_sequence_held(storage, namespace).await?;
        let bytes = match storage.read_bytes(self.named_package_dir(namespace).join(kind.filename())).await {
            Ok(bytes) => bytes,
            Err(err) if err.is_not_found() => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(serde_json::from_slice::<CachedContext>(&bytes).ok()
            .filter(|cache| cache.version == 1 && cache.revisions == revisions)
            .map(|cache| cache.context))
    }

    /// Cache context for the supplied snapshot, not authoritative state.
    ///
    /// # Errors
    /// The local sequence changed, is absent, or storage/serialization fails.
    pub async fn write_revision_context(&self, storage: &(impl Storage + Sync), namespace: &Namespace, kind: RevisionContextKind, expected: &[RevisionRef], context: serde_json::Value) -> Res {
        let _held = storage.lock_exclusive(self.package_lock(namespace)).await?;
        let revisions = self.recover_sequence_held(storage, namespace).await?;
        if revisions.is_empty() || revisions != expected {
            return Err(invalid("local revision sequence changed or is absent"));
        }
        let cache = CachedContext { version: 1, revisions, context };
        let bytes = serde_json::to_vec(&cache).map_err(|err| invalid(err.to_string()))?;
        storage.write_byte_stream(self.named_package_dir(namespace).join(kind.filename()), ByteStream::from(bytes)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::DomainRoot;
    use crate::io::storage::LocalStorage;

    fn reference(timestamp: i64, digit: char) -> RevisionRef {
        RevisionRef { timestamp, hash: digit.to_string().repeat(64) }
    }

    #[test]
    fn timestamps_are_strictly_ordered() -> Res {
        assert_eq!(next_revision_timestamp(None, 10)?, 10);
        assert_eq!(next_revision_timestamp(Some(10), 10)?, 11);
        assert_eq!(next_revision_timestamp(Some(10), 9)?, 11);
        assert!(next_revision_timestamp(Some(i64::MAX), 10).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn sequence_and_disposable_context() -> Res {
        let temp = tempfile::tempdir()?;
        let store = DomainRoot::new(temp.path()).registry("bucket")?;
        let storage = LocalStorage::new();
        let ns = Namespace::from(("a", "b"));
        let base = reference(9, 'a');
        let local = reference(10, 'b');
        for revision in [&base, &local] {
            storage.write_byte_stream(store.cached_manifest(&revision.hash), ByteStream::from(vec![0_u8])).await?;
        }
        let initial = vec![base.clone()];
        let pending = vec![base, local.clone()];
        store.replace_revision_sequence(&storage, &ns, &[], &initial).await?;
        store.write_revision_context(&storage, &ns, RevisionContextKind::Base, &initial, serde_json::json!({"etag": "observed"})).await?;
        assert!(store.read_revision_context(&storage, &ns, RevisionContextKind::Base).await?.is_some());
        store.replace_revision_sequence(&storage, &ns, &initial, &pending).await?;
        assert_eq!(store.read_revision_sequence(&storage, &ns).await?, pending);
        assert!(store.read_revision_context(&storage, &ns, RevisionContextKind::Base).await?.is_none());
        assert!(store.replace_revision_sequence(&storage, &ns, &initial, &[local]).await.is_err());
        storage.write_byte_stream(store.named_package_dir(&ns).join("latest.json"), ByteStream::from(b"unrecognized".to_vec())).await?;
        assert!(store.read_revision_context(&storage, &ns, RevisionContextKind::Latest).await?.is_none());
        assert_eq!(store.read_revision_sequence(&storage, &ns).await?, pending);

        // Simulate interruption between moving the old sequence aside and
        // landing its replacement. Recover without either context cache.
        let backup = store.revision_backup(&ns);
        storage.create_dir_all(backup.parent().expect("backup parent")).await?;
        storage.rename(store.named_package_dir(&ns), &backup).await?;
        assert_eq!(store.read_revision_sequence(&storage, &ns).await?, pending);
        assert!(!storage.exists(&backup).await);
        Ok(())
    }
}
