use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::track::Track;
use crate::types::{KnownPackaging, Packaging};
use crate::validation;

/// draft-ietf-moq-msf-02 §5: the catalog track MUST have this name.
pub const CATALOG_TRACK_NAME: &str = "catalog";

/// The catalog `version` this crate writes and reads (draft-ietf-moq-msf-02 §5.1.1).
pub const MSF_VERSION: &str = "draft-02";

/// The largest catalog object `Catalog::parse` reads.
const MAX_CATALOG_BYTES: usize = 1024 * 1024;

/// An independent catalog (draft-ietf-moq-msf-02 §5.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Catalog {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generated_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_complete: Option<bool>,
    pub tracks: Vec<Track>,
    /// Declared after `tracks`: serde writes the fields in declaration order,
    /// and draft-ietf-moq-msf-02 §5.1.7 recommends the list follow the
    /// tracks array.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub init_data_list: Option<Vec<InitData>>,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum CatalogParseError {
    /// Not JSON, or not an MSF catalog, such as one without `tracks`.
    Malformed(serde_json::Error),
    /// A `version` this crate does not understand, or none; draft-ietf-moq-msf-02
    /// §5.1.1 forbids parsing it.
    UnsupportedVersion(Option<String>),
    /// A delta update (§5.1.6).
    DeltaUpdate,
    /// A catalog the draft calls invalid: a malformed name or namespace, a
    /// dependency that does not resolve, or a track without a field its
    /// packaging and role require. Also one over this crate's limits: 1 MiB,
    /// 1,000 tracks, or a `depends` longer than the track list.
    Invalid(String),
}

impl fmt::Display for CatalogParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(error) => write!(f, "not an MSF catalog: {error}"),
            Self::UnsupportedVersion(Some(version)) => {
                write!(f, "MSF catalog version {version} is not {MSF_VERSION}")
            }
            Self::UnsupportedVersion(None) => write!(f, "MSF catalog has no version"),
            Self::DeltaUpdate => write!(f, "MSF catalog delta updates are not supported"),
            Self::Invalid(reason) => write!(f, "invalid MSF catalog: {reason}"),
        }
    }
}

impl std::error::Error for CatalogParseError {}

/// The `type` values draft-ietf-moq-msf-02 §5.1.7 defines for an
/// `initDataList` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KnownInitDataType {
    Inline,
    TrackProperty,
    ObjectProperty,
}

/// The `type` of an `initDataList` entry (draft-ietf-moq-msf-02 §5.1.7),
/// keeping a type the draft does not define.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InitDataType {
    Known(KnownInitDataType),
    Other(String),
}

impl KnownInitDataType {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::TrackProperty => "track-property",
            Self::ObjectProperty => "object-property",
        }
    }
}

impl From<KnownInitDataType> for InitDataType {
    fn from(init_data_type: KnownInitDataType) -> Self {
        Self::Known(init_data_type)
    }
}

impl InitDataType {
    /// The string `serde_json` writes for this init data type.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Known(init_data_type) => init_data_type.as_str(),
            Self::Other(value) => value,
        }
    }
}

/// An entry of `initDataList` (draft-ietf-moq-msf-02 §5.1.7), named by the
/// `initRef` of the tracks it initializes (§5.2.14).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InitData {
    pub id: String,
    pub r#type: InitDataType,
    /// Base64 for an `inline` entry; the hexadecimal property type for a
    /// `track-property` or `object-property` entry.
    pub data: String,
}

impl Catalog {
    /// `isComplete` is left absent: draft-ietf-moq-msf-02 §5.1.3 reserves it
    /// for a broadcast that will publish nothing more.
    pub fn new(tracks: Vec<Track>, generated_at_ms: u64) -> Self {
        Self {
            version: Some(MSF_VERSION.to_string()),
            generated_at: Some(generated_at_ms),
            is_complete: None,
            tracks,
            init_data_list: None,
        }
    }

    /// Reads a catalog object, refusing one without a `tracks` array (draft-ietf-moq-msf-02
    /// §5.1.4), one this crate cannot read as the draft requires (§5.1.1, §5.1.6) and one the
    /// draft calls invalid (§5.2.2, §5.2.3, §5.2.4.1, §5.2.15, §8.3). Also refuses a payload
    /// over 1 MiB, more than 1,000 tracks and a `depends` longer than the track list.
    pub fn parse(payload: &[u8]) -> Result<Self, CatalogParseError> {
        if payload.len() > MAX_CATALOG_BYTES {
            return Err(CatalogParseError::Invalid(format!(
                "{} bytes, more than {MAX_CATALOG_BYTES}",
                payload.len()
            )));
        }
        let document: Value =
            serde_json::from_slice(payload).map_err(CatalogParseError::Malformed)?;
        if document.get("deltaUpdate").is_some() {
            return Err(CatalogParseError::DeltaUpdate);
        }
        match document.get("version").and_then(Value::as_str) {
            Some(MSF_VERSION) => {}
            version => {
                return Err(CatalogParseError::UnsupportedVersion(
                    version.map(str::to_string),
                ));
            }
        }
        let catalog: Self =
            serde_json::from_value(document).map_err(CatalogParseError::Malformed)?;
        validation::validate(&catalog).map_err(CatalogParseError::Invalid)?;
        Ok(catalog)
    }

    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("an MSF catalog holds string keys and JSON values only")
    }

    pub fn loc_tracks(&self) -> impl Iterator<Item = &Track> {
        self.tracks
            .iter()
            .filter(|track| track.packaging == Packaging::Known(KnownPackaging::Loc))
    }

    /// The `data` of the inline `initDataList` entry `track`'s `initRef`
    /// names (draft-ietf-moq-msf-02 §5.1.7, §5.2.14). `None` for a
    /// `track-property` or `object-property` entry: the track or its objects
    /// carry that data (§12.2).
    pub fn init_data(&self, track: &Track) -> Option<&str> {
        let init_ref = track.init_ref.as_deref()?;
        self.init_data_list
            .iter()
            .flatten()
            .find(|entry| {
                entry.id == init_ref
                    && entry.r#type == InitDataType::Known(KnownInitDataType::Inline)
            })
            .map(|entry| entry.data.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::track::Dependency;
    use crate::types::{KnownPackaging, TrackRole};

    fn cmaf_tracks(count: usize) -> Vec<Track> {
        (0..count)
            .map(|index| Track::new(&format!("t{index}"), KnownPackaging::Cmaf, true))
            .collect()
    }

    #[test]
    fn a_catalog_over_1_mib_is_invalid() {
        // Arrange: a valid catalog padded with spaces
        let mut payload = Catalog::new(cmaf_tracks(1), 0).to_json();
        payload.resize(1024 * 1024, b' ');
        let at_limit = Catalog::parse(&payload);
        payload.push(b' ');

        // Act
        let over_limit = Catalog::parse(&payload);

        // Assert
        assert!(at_limit.is_ok(), "{at_limit:?}");
        assert!(matches!(over_limit, Err(CatalogParseError::Invalid(_))));
    }

    #[test]
    fn a_catalog_of_more_than_1000_tracks_is_invalid() {
        // Arrange
        let at_limit = Catalog::new(cmaf_tracks(1000), 0).to_json();
        let over_limit = Catalog::new(cmaf_tracks(1001), 0).to_json();

        // Act / Assert
        assert!(Catalog::parse(&at_limit).is_ok());
        assert!(matches!(
            Catalog::parse(&over_limit),
            Err(CatalogParseError::Invalid(_))
        ));
    }

    #[test]
    fn a_depends_longer_than_the_track_list_is_invalid() {
        // Arrange: two tracks, one of which names the render group of the other
        let parse_depending = |entries| {
            let mut tracks = cmaf_tracks(2);
            tracks[0].render_group = Some(1);
            tracks[1].depends = Some(vec![Dependency::RenderGroup(1); entries]);
            Catalog::parse(&Catalog::new(tracks, 0).to_json())
        };

        // Act
        let (as_long, longer) = (parse_depending(2), parse_depending(3));

        // Assert
        assert!(as_long.is_ok(), "{as_long:?}");
        assert!(matches!(longer, Err(CatalogParseError::Invalid(_))));
    }

    #[test]
    fn to_json_round_trips_through_parse() {
        // Arrange: an unknown role and init data entries of every type, including one the draft does not define
        let mut track = Track::new("slides", KnownPackaging::Loc, true);
        track.role = Some(TrackRole::Other("slideshow".to_string()));
        let init_data = track.set_inline_init_data("ERA=".to_string());
        let mut catalog = Catalog::new(vec![track], 1_759_924_160_383);
        catalog.init_data_list = Some(vec![
            init_data,
            InitData {
                id: "track-property".to_string(),
                r#type: KnownInitDataType::TrackProperty.into(),
                data: "0F".to_string(),
            },
            InitData {
                id: "object-property".to_string(),
                r#type: KnownInitDataType::ObjectProperty.into(),
                data: "0F".to_string(),
            },
            InitData {
                id: "url".to_string(),
                r#type: InitDataType::Other("url".to_string()),
                data: "https://example.com/init.mp4".to_string(),
            },
        ]);

        // Act
        let payload = catalog.to_json();

        // Assert
        assert_eq!(Catalog::parse(&payload).unwrap(), catalog);
    }

    #[test]
    fn as_str_is_the_string_serde_writes() {
        // Arrange
        let types = [
            InitDataType::Known(KnownInitDataType::Inline),
            InitDataType::Known(KnownInitDataType::TrackProperty),
            InitDataType::Known(KnownInitDataType::ObjectProperty),
            InitDataType::Other("url".to_string()),
        ];

        // Act / Assert
        for init_data_type in &types {
            assert_eq!(
                serde_json::to_value(init_data_type).unwrap(),
                init_data_type.as_str()
            );
        }
    }

    #[test]
    fn parse_reads_a_draft_02_catalog() {
        // Arrange
        let catalog = Catalog::new(
            vec![Track::new("video", KnownPackaging::Loc, true)],
            1_759_924_160_383,
        );
        let payload = serde_json::to_vec(&catalog).unwrap();

        // Act / Assert
        assert_eq!(Catalog::parse(&payload).unwrap(), catalog);
    }

    #[test]
    fn parse_refuses_a_version_it_does_not_understand_or_none() {
        // Arrange
        let draft_03 = br#"{"version":"draft-03","tracks":[]}"#;
        let unversioned = br#"{"tracks":[]}"#;

        // Act
        let draft_03 = Catalog::parse(draft_03);
        let unversioned = Catalog::parse(unversioned);

        // Assert
        assert!(matches!(
            draft_03,
            Err(CatalogParseError::UnsupportedVersion(Some(version))) if version == "draft-03"
        ));
        assert!(matches!(
            unversioned,
            Err(CatalogParseError::UnsupportedVersion(None))
        ));
    }

    #[test]
    fn parse_refuses_a_delta_update() {
        // Arrange: draft-ietf-moq-msf-02 §5.1.6, with no version as §5.3 requires
        let delta = br#"{"deltaUpdate":[{"op":"remove","tracks":[{"name":"video"}]}]}"#;

        // Act / Assert
        assert!(matches!(
            Catalog::parse(delta),
            Err(CatalogParseError::DeltaUpdate)
        ));
    }

    #[test]
    fn parse_refuses_an_invalid_catalog() {
        // Arrange
        let json = br#"{"version":"draft-02","tracks":[{"name":"timeline","packaging":"mediatimeline","isLive":true,"depends":["video"]}]}"#;

        // Act / Assert
        assert!(matches!(
            Catalog::parse(json),
            Err(CatalogParseError::Invalid(_))
        ));
    }

    #[test]
    fn parse_refuses_a_catalog_without_a_tracks_array() {
        // Arrange: draft-ietf-moq-msf-02 §5.1.4 requires the array
        let absent = br#"{"version":"draft-02"}"#;
        let null = br#"{"version":"draft-02","tracks":null}"#;

        // Act / Assert
        assert!(matches!(
            Catalog::parse(absent),
            Err(CatalogParseError::Malformed(_))
        ));
        assert!(matches!(
            Catalog::parse(null),
            Err(CatalogParseError::Malformed(_))
        ));
    }

    #[test]
    fn parse_refuses_what_is_not_a_catalog() {
        // Act / Assert
        assert!(matches!(
            Catalog::parse(b"not json"),
            Err(CatalogParseError::Malformed(_))
        ));
        assert!(matches!(
            Catalog::parse(br#"{"version":"draft-02","tracks":[{"name":"video"}]}"#),
            Err(CatalogParseError::Malformed(_))
        ));
    }

    #[test]
    fn new_is_an_independent_draft_02_catalog_without_is_complete() {
        // Act
        let catalog = Catalog::new(
            vec![Track::new("video", KnownPackaging::Loc, true)],
            1_759_924_160_383,
        );

        // Assert
        assert_eq!(
            serde_json::to_string(&catalog).unwrap(),
            r#"{"version":"draft-02","generatedAt":1759924160383,"tracks":[{"name":"video","packaging":"loc","isLive":true}]}"#
        );
    }

    #[test]
    fn init_data_list_follows_the_tracks_array() {
        // Arrange
        let mut track = Track::new("audio", KnownPackaging::Loc, true);
        let init_data = track.set_inline_init_data("ERA=".to_string());
        let mut catalog = Catalog::new(vec![track], 1_759_924_160_383);
        catalog.init_data_list = Some(vec![init_data]);

        // Act
        let json = serde_json::to_string(&catalog).unwrap();

        // Assert
        assert_eq!(
            json,
            r#"{"version":"draft-02","generatedAt":1759924160383,"tracks":[{"name":"audio","packaging":"loc","isLive":true,"initRef":"audio"}],"initDataList":[{"id":"audio","type":"inline","data":"ERA="}]}"#
        );
    }

    #[test]
    fn loc_tracks_skips_the_tracks_of_other_packagings() {
        // Arrange
        let catalog = Catalog::new(
            vec![
                Track::new("video", KnownPackaging::Loc, true),
                Track::new("cmaf", KnownPackaging::Cmaf, true),
                Track::new("audio", KnownPackaging::Loc, true),
            ],
            0,
        );

        // Act
        let names: Vec<&str> = catalog
            .loc_tracks()
            .map(|track| track.name.as_str())
            .collect();

        // Assert
        assert_eq!(names, ["video", "audio"]);
    }

    #[test]
    fn init_data_is_the_data_of_the_inline_entry_init_ref_names() {
        // Arrange
        let mut video = Track::new("video", KnownPackaging::Cmaf, true);
        let video_init = video.set_inline_init_data("VklE".to_string());
        let mut audio = Track::new("audio", KnownPackaging::Cmaf, true);
        let audio_init = audio.set_inline_init_data("QVVE".to_string());
        let mut property = Track::new("property", KnownPackaging::Cmaf, true);
        property.init_ref = Some("property-init".to_string());
        let mut dangling = Track::new("dangling", KnownPackaging::Cmaf, true);
        dangling.init_ref = Some("missing".to_string());
        let unreferenced = Track::new("plain", KnownPackaging::Cmaf, true);
        let mut catalog = Catalog::new(vec![], 0);
        catalog.init_data_list = Some(vec![
            video_init,
            audio_init,
            InitData {
                id: "property-init".to_string(),
                r#type: KnownInitDataType::TrackProperty.into(),
                data: "0F".to_string(),
            },
        ]);

        // Act / Assert
        assert_eq!(catalog.init_data(&audio), Some("QVVE"));
        assert_eq!(catalog.init_data(&video), Some("VklE"));
        assert_eq!(catalog.init_data(&property), None);
        assert_eq!(catalog.init_data(&dangling), None);
        assert_eq!(catalog.init_data(&unreferenced), None);
    }

    #[test]
    fn a_catalog_with_unresolvable_init_data_still_parses() {
        // Arrange: the list precedes the tracks, its entry has a type the draft does not define, and the initRef names no entry
        let json = r#"{"version":"draft-02","initDataList":[{"id":"init-url","type":"url","data":"https://example.com/init.mp4"}],"tracks":[{"name":"video","packaging":"cmaf","isLive":true,"initRef":"init-hd"}]}"#;

        // Act
        let catalog: Catalog = serde_json::from_str(json).unwrap();

        // Assert
        assert_eq!(
            catalog.init_data_list.unwrap()[0].r#type,
            InitDataType::Other("url".to_string())
        );
        assert_eq!(catalog.tracks[0].init_ref.as_deref(), Some("init-hd"));
    }
}
