//! Turns the freshly built shards of a base snapshot into one shared vocabulary
//! plus one 280-byte dictionary per shard.
//!
//! A shard build writes a self-contained dictionary, because that is the only
//! shape an overlay or a merge output needs. This pass replaces it, before the
//! manifest is published, so the shards stop duplicating the key table: the keys
//! and every shard's presence bitmap live in `vocab-<hash>.bin`, which the manifest
//! names, and each shard keeps only its own four-byte offsets. The pass is
//! idempotent — a reused shard already holds the dictionary it would write — so a
//! rebuild only ever adds the vocabulary file it needs.

use super::*;
use crate::index_engine::segment::{term_dict_bucket_id, TermDictionary};
use std::collections::HashSet;

pub(super) fn install_base_snapshot_vocabulary(
    index_root: &Path,
    segments: &mut [SegmentRef],
    shards: &mut [WorkspaceBaseSnapshotShardMetadata],
    previous_vocabulary: Option<&Arc<Vocabulary>>,
) -> Result<Option<VocabularyRef>> {
    if shards.is_empty() {
        return Ok(None);
    }
    if shards.len() == 1 {
        // One shard has nothing to deduplicate: the bitmap and its ranks would be
        // pure overhead on top of the dictionary the shard already stores, which
        // is why such a snapshot keeps its dictionary inline and names no
        // vocabulary at all.
        if previous_vocabulary.is_some() {
            let shard = &mut shards[0];
            let path = index_root
                .join("segments")
                .join(&shard.segment_id)
                .join(TERM_DICT_FILE);
            let bytes = fs::read(&path)?;
            if TermDictionary::parse_header(&bytes, &path)?
                .shard_index
                .is_some()
            {
                let mut entries = read_term_dict_entries(&path, previous_vocabulary)?;
                entries.sort_unstable_by_key(|entry| (term_dict_bucket_id(entry.key), entry.key));
                fs::remove_file(&path)?;
                let mut writer = TermDictStreamWriter::create(&path)?;
                for entry in entries {
                    writer.push_entry(entry.key, entry.postings_offset)?;
                }
                writer.finish()?;
                let size = shard
                    .size_bytes
                    .saturating_sub(bytes.len() as u64)
                    .saturating_add(fs::metadata(&path)?.len());
                shard.size_bytes = size;
                segments[0].size_bytes = size;
            }
        }
        return Ok(None);
    }
    // The slice index of a shard is its position here: the dictionary marker
    // stores it, so this order has to stay stable for a given shard count.
    shards.sort_unstable_by_key(|shard| shard.shard_id);

    let segments_dir = index_root.join("segments");
    let mut shard_entries = Vec::with_capacity(shards.len());
    for shard in shards.iter() {
        let path = segments_dir.join(&shard.segment_id).join(TERM_DICT_FILE);
        shard_entries.push(read_term_dict_entries(&path, previous_vocabulary)?);
    }

    // The image holds the keys, presence bitmaps and ranks; each shard's offsets
    // stay in its own dictionary, indexed by the rank the image returns.
    let (image, shard_offsets) = VocabularyImage::new(&shard_entries)?;
    let artifact = image.write(index_root)?;

    for (shard_index, shard) in shards.iter_mut().enumerate() {
        let path = segments_dir.join(&shard.segment_id).join(TERM_DICT_FILE);
        let previous_bytes = fs::metadata(&path)?.len();
        write_shard_dictionary(&path, shard_index as u32, &shard_offsets[shard_index])?;
        let current_bytes = fs::metadata(&path)?.len();
        if previous_bytes != current_bytes {
            shard.size_bytes = shard
                .size_bytes
                .saturating_sub(previous_bytes)
                .saturating_add(current_bytes);
            for segment in segments.iter_mut() {
                if segment.id.0 == shard.segment_id {
                    segment.size_bytes = segment
                        .size_bytes
                        .saturating_sub(previous_bytes)
                        .saturating_add(current_bytes);
                }
            }
        }
    }

    Ok(Some(VocabularyRef {
        file: artifact.name,
        key_count: artifact.key_count as u64,
        shard_count: artifact.shard_count as u64,
    }))
}

/// Rewrite a shard's dictionary with its offset column, unless the file already
/// holds exactly those bytes. Preserve the published hard link on an exact match.
fn write_shard_dictionary(path: &Path, shard_index: u32, offsets: &[u32]) -> Result<()> {
    let expected = external_term_dict_bytes(shard_index, offsets)?;
    if fs::metadata(path).map(|meta| meta.len()).ok() == Some(expected.len() as u64) {
        let existing = fs::read(path)?;
        if existing == expected {
            return Ok(());
        }
    }
    // Break any hard link into a published snapshot before writing.
    if path.exists() {
        fs::remove_file(path)?;
    }
    write_external_term_dict(path, shard_index, offsets)
}

/// Called under the base build lock after manifest GC. A reader in another
/// process keeps a shared lock on its directory until its last lazy lookup.
pub(super) fn remove_unreferenced_vocabularies(
    index_root: &Path,
    keep: &HashSet<String>,
) -> Result<()> {
    let mut live_blocks = HashSet::new();
    let mut blocks = Vec::new();
    for entry in fs::read_dir(index_root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(VOCAB_FILE_PREFIX) {
            blocks.push(entry.path());
        } else if name.starts_with(VOCAB_DIRECTORY_PREFIX) {
            let path = entry.path();
            if !keep.contains(name) {
                let file = std::fs::File::open(&path)?;
                match file.try_lock() {
                    Ok(()) => {
                        fs::remove_file(&path)?;
                        continue;
                    }
                    Err(std::fs::TryLockError::WouldBlock) => {}
                    Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
                }
            }
            live_blocks.extend(vocabulary_directory_blocks(&fs::read(path)?)?);
        }
    }
    for block in blocks {
        if !block
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| live_blocks.contains(name))
        {
            fs::remove_file(block)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index_engine::manifest::SegmentRef;
    use crate::index_engine::segment::{write_term_dict_file, TermDictionary};
    #[cfg(unix)]
    use crate::index_engine::segment::{TERM_DICT_HEADER_LEN, TERM_FLAG_EXTERNAL};
    use std::collections::HashMap;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    fn segment_ref(id: &str) -> SegmentRef {
        SegmentRef {
            applied_delete_seq_no: 0,
            id: SegmentId(id.to_string()),
            min_seq_no: 0,
            max_seq_no: 0,
            doc_count: 1,
            size_bytes: 0,
        }
    }

    fn shard(shard_id: u32, segment_id: &str) -> WorkspaceBaseSnapshotShardMetadata {
        WorkspaceBaseSnapshotShardMetadata {
            shard_id,
            fingerprint: format!("fingerprint-{shard_id}"),
            segment_id: segment_id.to_string(),
            doc_count: 1,
            size_bytes: 0,
        }
    }

    /// Writes a self-contained shard dictionary the way a shard build does, and
    /// returns the entries it actually stored.
    fn write_shard(index_root: &Path, segment_id: &str, keys: &[u64]) -> Vec<(u64, u32)> {
        let dir = index_root.join("segments").join(segment_id);
        fs::create_dir_all(&dir).expect("shard dir");
        let postings = keys
            .iter()
            .map(|key| (*key, vec![0u32]))
            .collect::<HashMap<u64, Vec<u32>>>();
        write_term_dict_file(&dir.join(TERM_DICT_FILE), &postings).expect("shard dictionary");
        read_term_dict_entries(&dir.join(TERM_DICT_FILE), None)
            .expect("read the dictionary back")
            .into_iter()
            .map(|entry| (entry.key, entry.postings_offset))
            .collect()
    }

    fn expected_for(entries: &[(u64, u32)], keys: &[u64]) -> Vec<Option<u32>> {
        keys.iter()
            .map(|key| {
                entries
                    .iter()
                    .find(|(candidate, _)| candidate == key)
                    .map(|(_, offset)| *offset)
            })
            .collect()
    }

    fn dictionary_lookups(
        index_root: &Path,
        segment_id: &str,
        vocabulary: &Arc<Vocabulary>,
        keys: &[u64],
    ) -> Vec<Option<u32>> {
        let dictionary = TermDictionary::open_with(
            &index_root
                .join("segments")
                .join(segment_id)
                .join(TERM_DICT_FILE),
            Some(Arc::clone(vocabulary)),
        )
        .expect("open shard dictionary");
        keys.iter()
            .map(|key| dictionary.postings_offset(*key))
            .collect()
    }

    #[test]
    #[cfg(unix)]
    fn installing_a_vocabulary_preserves_every_shard_lookup() {
        let temp = tempfile::tempdir().expect("temp dir");
        let index_root = temp.path();
        let left = write_shard(index_root, "seg-left", &[10, 20, 30]);
        let right = write_shard(index_root, "seg-right", &[20, 40]);

        let mut segments = vec![segment_ref("seg-left"), segment_ref("seg-right")];
        let mut shards = vec![shard(1, "seg-right"), shard(0, "seg-left")];
        let reference =
            install_base_snapshot_vocabulary(index_root, &mut segments, &mut shards, None)
                .expect("install vocabulary")
                .expect("a two-shard snapshot shares a vocabulary");

        assert_eq!(reference.shard_count, 2);
        assert_eq!(reference.key_count, 4, "10, 20, 30 and 40, once each");
        let vocabulary = Vocabulary::open(&index_root.join(&reference.file)).expect("open");
        let all_keys = [10u64, 20, 30, 40, 50];

        assert_eq!(
            dictionary_lookups(index_root, "seg-left", &vocabulary, &all_keys),
            expected_for(&left, &all_keys)
        );
        assert_eq!(
            dictionary_lookups(index_root, "seg-right", &vocabulary, &all_keys),
            expected_for(&right, &all_keys)
        );
        assert_eq!(
            dictionary_lookups(index_root, "seg-left", &vocabulary, &all_keys)[1],
            Some(left[1].1)
        );

        // Shard order is what the dictionary records, so it has to be the shard id
        // order and not the order the build produced.
        assert_eq!(shards[0].shard_id, 0);
        let left_marker = fs::read(index_root.join("segments/seg-left/term_dict.bin")).unwrap();
        assert_eq!(
            left_marker.len(),
            TERM_DICT_HEADER_LEN + 4 * left.len(),
            "a shard stores its own offset column and nothing else"
        );
        assert_eq!(
            u32::from_le_bytes(left_marker[12..16].try_into().unwrap()),
            TERM_FLAG_EXTERNAL
        );
        assert_eq!(
            u32::from_le_bytes(left_marker[20..24].try_into().unwrap()),
            0,
            "the first shard owns slice 0"
        );
        let right_marker = fs::read(index_root.join("segments/seg-right/term_dict.bin")).unwrap();
        assert_eq!(
            u32::from_le_bytes(right_marker[20..24].try_into().unwrap()),
            1,
            "the second shard owns slice 1"
        );

        // A second pass over the same shards must not rewrite them: this is what
        // keeps a published segment directory hard-linkable into the next build.
        let left_inode = fs::metadata(index_root.join("segments/seg-left/term_dict.bin"))
            .unwrap()
            .ino();
        let mut segments_again = vec![segment_ref("seg-left"), segment_ref("seg-right")];
        let mut shards_again = vec![shard(0, "seg-left"), shard(1, "seg-right")];
        let second = install_base_snapshot_vocabulary(
            index_root,
            &mut segments_again,
            &mut shards_again,
            Some(&vocabulary),
        )
        .expect("reinstall vocabulary")
        .expect("vocabulary reference");
        assert_eq!(
            second.file, reference.file,
            "the same shards give the same vocabulary"
        );
        assert_eq!(
            fs::metadata(index_root.join("segments/seg-left/term_dict.bin"))
                .unwrap()
                .ino(),
            left_inode,
            "a reused shard keeps the exact dictionary file it published"
        );
    }

    #[test]
    fn only_the_vocabulary_the_published_manifest_names_survives() {
        fn entries(keys: &[(u64, u32)]) -> Vec<crate::index_engine::segment::TermDictEntry> {
            keys.iter()
                .map(
                    |(key, offset)| crate::index_engine::segment::TermDictEntry {
                        key: *key,
                        postings_offset: *offset,
                    },
                )
                .collect()
        }

        let temp = tempfile::tempdir().expect("temp dir");
        let index_root = temp.path();
        let kept = VocabularyImage::new(&[entries(&[(1, 1), (2, 2)]), entries(&[(2, 3)])])
            .expect("image")
            .0;
        let kept_artifact = kept.write(index_root).expect("write vocabulary");
        let kept_blocks = kept
            .block_files()
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>();

        // A directory from an earlier build, one of its blocks, and a block no
        // directory names: only the first two may survive the sweep.
        let stale = VocabularyImage::new(&[entries(&[(9, 1)]), entries(&[(9, 2)])])
            .expect("image")
            .0;
        let stale_artifact = stale.write(index_root).expect("write stale vocabulary");
        fs::write(
            index_root.join("vocab-000000000000000000000000.bin"),
            b"orphan",
        )
        .expect("orphan block");
        fs::write(index_root.join("BASE_SNAPSHOT_KEY"), b"key").expect("write key");

        remove_unreferenced_vocabularies(index_root, &HashSet::from([kept_artifact.name.clone()]))
            .expect("sweep");
        assert!(
            index_root.join(&kept_artifact.name).exists(),
            "the directory the manifest names survives"
        );
        for block in &kept_blocks {
            assert!(index_root.join(block).exists(), "{block} is still named");
        }
        assert!(!index_root.join(&stale_artifact.name).exists());
        assert!(!index_root
            .join("vocab-000000000000000000000000.bin")
            .exists());
        assert!(
            index_root.join("BASE_SNAPSHOT_KEY").exists(),
            "the sweep only owns vocabulary files"
        );

        let live = Vocabulary::open(&index_root.join(&kept_artifact.name)).unwrap();
        remove_unreferenced_vocabularies(index_root, &HashSet::new()).expect("sweep while pinned");
        assert!(live.offset_index(0, 1).is_some());
        drop(live);
        remove_unreferenced_vocabularies(index_root, &HashSet::new()).expect("sweep");
        for block in &kept_blocks {
            assert!(
                !index_root.join(block).exists(),
                "a snapshot without a vocabulary keeps no block"
            );
        }
        assert!(!index_root.join(&kept_artifact.name).exists());
    }

    #[test]
    #[cfg(unix)]
    fn a_changed_vocabulary_leaves_untouched_shard_dictionaries_alone() {
        let temp = tempfile::tempdir().expect("temp dir");
        let index_root = temp.path();
        write_shard(index_root, "seg-left", &[10, 20]);
        write_shard(index_root, "seg-right", &[20]);
        let mut segments = vec![segment_ref("seg-left"), segment_ref("seg-right")];
        let mut shards = vec![shard(0, "seg-left"), shard(1, "seg-right")];
        let first = install_base_snapshot_vocabulary(index_root, &mut segments, &mut shards, None)
            .expect("install")
            .expect("vocabulary");
        let vocabulary = Vocabulary::open(&index_root.join(&first.file)).expect("open");
        let left_entries = read_term_dict_entries(
            &index_root.join("segments/seg-left/term_dict.bin"),
            Some(&vocabulary),
        )
        .expect("left entries")
        .into_iter()
        .map(|entry| (entry.key, entry.postings_offset))
        .collect::<Vec<_>>();
        let left_inode = fs::metadata(index_root.join("segments/seg-left/term_dict.bin"))
            .unwrap()
            .ino();

        // One new gram in the right shard changes the vocabulary naming every
        // shard reads through, but the left shard's own file must not move.
        write_shard(index_root, "seg-right", &[20, 77]);
        let mut segments = vec![segment_ref("seg-left"), segment_ref("seg-right")];
        let mut shards = vec![shard(0, "seg-left"), shard(1, "seg-right")];
        let second = install_base_snapshot_vocabulary(
            index_root,
            &mut segments,
            &mut shards,
            Some(&vocabulary),
        )
        .expect("reinstall")
        .expect("vocabulary");
        assert_ne!(
            second.file, first.file,
            "the vocabulary is content addressed"
        );
        assert!(
            index_root.join(&first.file).exists(),
            "the pass only writes; the stale sweep runs once the manifest is published"
        );
        assert_eq!(
            fs::metadata(index_root.join("segments/seg-left/term_dict.bin"))
                .unwrap()
                .ino(),
            left_inode,
            "the untouched shard's dictionary marker is unchanged"
        );

        let vocabulary = Vocabulary::open(&index_root.join(&second.file)).expect("open");
        assert_eq!(
            dictionary_lookups(index_root, "seg-left", &vocabulary, &[10, 20, 77]),
            expected_for(&left_entries, &[10, 20, 77])
        );
        let right_entries = read_term_dict_entries(
            &index_root.join("segments/seg-right/term_dict.bin"),
            Some(&vocabulary),
        )
        .expect("right entries");
        let right_entries = right_entries
            .into_iter()
            .map(|entry| (entry.key, entry.postings_offset))
            .collect::<Vec<_>>();
        assert_eq!(
            dictionary_lookups(index_root, "seg-right", &vocabulary, &[20, 77]),
            expected_for(&right_entries, &[20, 77])
        );
    }
}
