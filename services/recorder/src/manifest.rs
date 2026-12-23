use std::path::{Path as LocalPath, PathBuf};

use anyhow::{Context, Result};
use mediapack::Timestamp;
use object_store::{ObjectStoreExt, buffered::BufReader, path::Path};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::{
    composite::MemberFiles,
    recording::RecordedFile,
    store::{RecordingKey, RecordingStore},
};

pub(crate) const MANIFEST_NAME: &str = "manifest.json";

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub(crate) members: Vec<ManifestMember>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ManifestMember {
    pub(crate) namespace: String,
    pub(crate) files: Vec<ManifestFile>,
    #[serde(rename = "screen_share_files", default)]
    pub(crate) screen_share: Vec<ManifestFile>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ManifestFile {
    pub(crate) key: String,
    pub(crate) capture_origin_us: u64,
}

pub(crate) fn manifest(members: &[MemberFiles], failed_uploads: &[PathBuf]) -> Manifest {
    let listed = |files: &[RecordedFile]| -> Vec<ManifestFile> {
        files
            .iter()
            .filter(|file| !failed_uploads.contains(&file.path))
            .filter_map(|file| {
                Some(ManifestFile {
                    key: file.key.as_ref()?.to_string(),
                    capture_origin_us: file.capture_origin?.micros(),
                })
            })
            .collect()
    };
    let members = members
        .iter()
        .filter_map(|member| {
            let files = listed(&member.files);
            let screen_share = listed(&member.screen_share);
            (!files.is_empty() || !screen_share.is_empty()).then(|| ManifestMember {
                namespace: member.namespace.clone(),
                files,
                screen_share,
            })
        })
        .collect();
    Manifest { members }
}

pub(crate) async fn open_manifest(
    store: &RecordingStore,
    key: &RecordingKey,
    work_dir: &LocalPath,
) -> Result<Manifest> {
    let manifest = store
        .read_manifest(key)
        .await?
        .with_context(|| format!("recording {} has no manifest", key.id()))?;
    tokio::fs::create_dir_all(work_dir)
        .await
        .with_context(|| format!("cannot create {}", work_dir.display()))?;
    Ok(manifest)
}

pub(crate) async fn download_all(
    store: &RecordingStore,
    listed: Vec<ManifestFile>,
    work_dir: &LocalPath,
) -> Vec<RecordedFile> {
    let mut files = Vec::new();
    for file in listed {
        let key = file.key.clone();
        match download_one(store, file, work_dir).await {
            Ok(recorded) => files.push(recorded),
            Err(error) => {
                tracing::warn!(object_key = %key, error = format!("{error:#}"), "leaving out a file that cannot be read");
            }
        }
    }
    files
}

pub(crate) async fn download_all_strict(
    store: &RecordingStore,
    listed: Vec<ManifestFile>,
    work_dir: &LocalPath,
) -> Result<Vec<RecordedFile>> {
    let mut files = Vec::with_capacity(listed.len());
    for file in listed {
        files.push(download_one(store, file, work_dir).await?);
    }
    Ok(files)
}

async fn download_one(
    store: &RecordingStore,
    file: ManifestFile,
    work_dir: &LocalPath,
) -> Result<RecordedFile> {
    let key = Path::parse(&file.key).with_context(|| format!("malformed key {}", file.key))?;
    let capture_origin = Timestamp::from_micros(file.capture_origin_us);
    let path = work_dir.join(format!(
        "{}.mp4",
        crate::archive_chunks::digest(key.as_ref().as_bytes())
    ));
    download(store, &key, &path)
        .await
        .with_context(|| format!("cannot read {key}"))?;
    Ok(RecordedFile {
        path,
        key: Some(key),
        capture_origin: Some(capture_origin),
    })
}

async fn download(store: &RecordingStore, key: &Path, path: &PathBuf) -> Result<()> {
    let object_store = store.object_store();
    let meta = object_store.head(key).await?;
    let mut reader = BufReader::new(object_store, &meta);
    let mut file = tokio::fs::File::create(path)
        .await
        .with_context(|| format!("cannot create {}", path.display()))?;
    tokio::io::copy(&mut reader, &mut file).await?;
    file.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use mediapack::Timestamp;
    use object_store::path::Path;
    use serde_json::{from_value, json, to_value};

    use super::*;
    use crate::{recording::RecordedFile, test_support::scratch_dir};

    fn file(name: &str, key: Option<&str>, origin_us: Option<u64>) -> RecordedFile {
        RecordedFile {
            path: PathBuf::from(name),
            key: key.map(Path::from),
            capture_origin: origin_us.map(Timestamp::from_micros),
        }
    }

    #[test]
    fn lists_only_the_uploaded_files_with_media() {
        // Arrange: b's only upload failed, and a-2.mp4 holds no media
        let members = [
            MemberFiles {
                namespace: "anon/room/a".to_string(),
                files: vec![
                    file("a-1.mp4", Some("1/anon/room/a/10-1.mp4"), Some(1_000)),
                    file("a-2.mp4", Some("1/anon/room/a/10-2.mp4"), None),
                ],
                screen_share: vec![file(
                    "a-share.mp4",
                    Some("1/anon/room/a/screenshare/10-1.mp4"),
                    Some(3_000),
                )],
            },
            MemberFiles {
                namespace: "anon/room/b".to_string(),
                files: vec![file("b-1.mp4", Some("1/anon/room/b/20-1.mp4"), Some(2_000))],
                screen_share: Vec::new(),
            },
        ];

        // Act
        let manifest = to_value(manifest(&members, &[PathBuf::from("b-1.mp4")])).unwrap();

        // Assert
        assert_eq!(
            manifest.to_string(),
            concat!(
                r#"{"members":[{"files":[{"capture_origin_us":1000,"key":"1/anon/room/a/10-1.mp4"}],"#,
                r#""namespace":"anon/room/a","screen_share_files":[{"capture_origin_us":3000,"#,
                r#""key":"1/anon/room/a/screenshare/10-1.mp4"}]}]}"#,
            )
        );
        assert_eq!(
            manifest,
            json!({ "members": [{
                "namespace": "anon/room/a",
                "files": [{ "key": "1/anon/room/a/10-1.mp4", "capture_origin_us": 1_000 }],
                "screen_share_files": [
                    { "key": "1/anon/room/a/screenshare/10-1.mp4", "capture_origin_us": 3_000 },
                ],
            }] })
        );
        assert_eq!(
            from_value::<Manifest>(manifest).unwrap().members,
            [ManifestMember {
                namespace: "anon/room/a".to_string(),
                files: vec![ManifestFile {
                    key: "1/anon/room/a/10-1.mp4".to_string(),
                    capture_origin_us: 1_000,
                }],
                screen_share: vec![ManifestFile {
                    key: "1/anon/room/a/screenshare/10-1.mp4".to_string(),
                    capture_origin_us: 3_000,
                }],
            }]
        );
    }

    #[test]
    fn reads_a_manifest_without_screen_shares() {
        // Arrange
        let manifest = json!({ "members": [{
            "namespace": "anon/room/a",
            "files": [{ "key": "1/anon/room/a/10-1.mp4", "capture_origin_us": 1_000 }],
        }] });

        // Act
        let members = from_value::<Manifest>(manifest).unwrap().members;

        // Assert
        assert_eq!(members[0].files.len(), 1);
        assert!(members[0].screen_share.is_empty());
    }

    #[tokio::test]
    async fn strict_download_fails_on_a_missing_file_while_tolerant_download_leaves_it_out() {
        // Arrange: one listed file exists and another is missing
        let dir = scratch_dir();
        let store =
            RecordingStore::open(&url::Url::from_directory_path(dir.join("store")).unwrap())
                .unwrap();
        let key = crate::store::RecordingKey::new("anon", "1").unwrap();
        let present = store.recording_dir(&key).join("present.mp4");
        let missing = store.recording_dir(&key).join("missing.mp4");
        store
            .object_store()
            .put(&present, object_store::PutPayload::from("data"))
            .await
            .unwrap();
        let listed = || {
            vec![
                ManifestFile {
                    key: present.to_string(),
                    capture_origin_us: 1_000,
                },
                ManifestFile {
                    key: missing.to_string(),
                    capture_origin_us: 2_000,
                },
            ]
        };

        // Act
        let tolerant = download_all(&store, listed(), &dir).await;
        let strict = download_all_strict(&store, listed(), &dir).await;

        // Assert: tolerant drops the missing file; strict fails and names it
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(tolerant.len(), 1);
        let error = strict.unwrap_err();
        assert!(format!("{error:#}").contains("missing.mp4"), "{error:#}");
    }

    #[tokio::test]
    async fn strict_and_tolerant_downloads_read_files_of_encoded_keys() {
        // Arrange: two files whose room and participant names need percent-encoding, one long enough
        // to exceed the file name limit when the encoded key is used as the local name
        let dir = scratch_dir();
        let store =
            RecordingStore::open(&url::Url::from_directory_path(dir.join("store")).unwrap())
                .unwrap();
        let key = crate::store::RecordingKey::new("anon", "1").unwrap();
        let japanese = store
            .recording_dir(&key)
            .join("会議室")
            .join("内田")
            .join("10-1.mp4");
        let long = store
            .recording_dir(&key)
            .join("あ".repeat(20))
            .join("い".repeat(20))
            .join("10-1.mp4");
        for path in [&japanese, &long] {
            store
                .object_store()
                .put(path, object_store::PutPayload::from("data"))
                .await
                .unwrap();
        }
        let listed = || {
            vec![
                ManifestFile {
                    key: japanese.to_string(),
                    capture_origin_us: 1_000,
                },
                ManifestFile {
                    key: long.to_string(),
                    capture_origin_us: 2_000,
                },
            ]
        };

        // Act
        let tolerant = download_all(&store, listed(), &dir).await;
        let strict = download_all_strict(&store, listed(), &dir).await;

        // Assert: both downloads find both stored objects under their parsed keys
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(tolerant.len(), 2);
        let strict = strict.unwrap();
        assert_eq!(strict.len(), 2);
        assert_eq!(strict[0].key.as_ref(), Some(&japanese));
        assert_eq!(strict[1].key.as_ref(), Some(&long));
        assert_ne!(strict[0].path, strict[1].path);
    }
}
