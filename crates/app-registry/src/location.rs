use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use object_store::path::Path as ObjectPath;

const DEFAULT_OBJECT: &str = "registry.json";

pub enum Location {
    CloudStorage { bucket: String, object: String },
    File(PathBuf),
}

pub struct LocationVariables<'a> {
    pub file: &'a str,
    pub bucket: &'a str,
    pub object: &'a str,
}

impl Location {
    /// Returns `None` when the bucket and file variables are both unset or empty. Fails when both
    /// are set.
    pub fn from_env(variables: &LocationVariables) -> anyhow::Result<Option<Self>> {
        match (
            non_empty_env(variables.bucket),
            non_empty_env(variables.file),
        ) {
            (Some(_), Some(_)) => bail!("set {} or {}, not both", variables.bucket, variables.file),
            (Some(bucket), None) => Ok(Some(Self::CloudStorage {
                bucket,
                object: non_empty_env(variables.object)
                    .unwrap_or_else(|| DEFAULT_OBJECT.to_owned()),
            })),
            (None, Some(file)) => Ok(Some(Self::File(PathBuf::from(file)))),
            (None, None) => Ok(None),
        }
    }

    /// Whether `self` and `other` name the same document: one bucket and one object path as Cloud
    /// Storage parses them (`registry.json` and `/registry.json` are one object), or one file once
    /// `.`, `..`, and symlinks of its existing part are resolved. Fails for an invalid object path.
    pub fn same_document(&self, other: &Self) -> anyhow::Result<bool> {
        Ok(match (self, other) {
            (
                Self::CloudStorage { bucket, object },
                Self::CloudStorage {
                    bucket: other_bucket,
                    object: other_object,
                },
            ) => bucket == other_bucket && object_path(object)? == object_path(other_object)?,
            (Self::File(path), Self::File(other_path)) => resolved(path)? == resolved(other_path)?,
            _ => false,
        })
    }
}

fn object_path(object: &str) -> anyhow::Result<ObjectPath> {
    ObjectPath::parse(object).with_context(|| format!("{object} is not a valid object path"))
}

/// `path` made absolute, through the real path of the file or else of its directory, so that a file
/// that does not exist yet still compares.
fn resolved(path: &Path) -> anyhow::Result<PathBuf> {
    if let Ok(real) = path.canonicalize() {
        return Ok(real);
    }
    let absolute = std::path::absolute(path)
        .with_context(|| format!("cannot make {} absolute", path.display()))?;
    Ok(match (absolute.parent(), absolute.file_name()) {
        (Some(directory), Some(name)) => match directory.canonicalize() {
            Ok(directory) => directory.join(name),
            Err(_) => absolute,
        },
        _ => absolute,
    })
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(object: &str) -> Location {
        Location::CloudStorage {
            bucket: "bucket".into(),
            object: object.into(),
        }
    }

    #[test]
    fn object_paths_name_the_same_document_after_parsing() {
        // Act / Assert
        assert!(
            object("registry.json")
                .same_document(&object("/registry.json"))
                .unwrap()
        );
        assert!(
            !object("registry.json")
                .same_document(&object("projects.json"))
                .unwrap()
        );
        assert!(
            !object("registry.json")
                .same_document(&Location::CloudStorage {
                    bucket: "other".into(),
                    object: "registry.json".into(),
                })
                .unwrap()
        );
        assert!(object("a//b").same_document(&object("a/b")).is_err());
    }

    #[test]
    fn file_paths_name_the_same_document_after_resolving_dots_whether_or_not_the_file_exists() {
        // Arrange
        let directory =
            std::env::temp_dir().join(format!("app-registry-location-{}", std::process::id()));
        std::fs::create_dir_all(directory.join("nested")).unwrap();
        let file = |relative: &str| Location::File(directory.join(relative));

        // Act
        let missing = file("registry.json").same_document(&file("nested/../registry.json"));
        std::fs::write(directory.join("registry.json"), "[]").unwrap();
        let existing = file("./registry.json").same_document(&file("nested/../registry.json"));
        let other = file("registry.json").same_document(&file("projects.json"));
        std::fs::remove_dir_all(&directory).unwrap();

        // Assert
        assert!(missing.unwrap());
        assert!(existing.unwrap());
        assert!(!other.unwrap());
    }
}
