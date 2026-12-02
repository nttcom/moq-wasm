use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KnownPackaging {
    Loc,
    Cmaf,
    MediaTimeline,
    EventTimeline,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Packaging {
    Known(KnownPackaging),
    Other(String),
}

impl KnownPackaging {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Loc => "loc",
            Self::Cmaf => "cmaf",
            Self::MediaTimeline => "mediatimeline",
            Self::EventTimeline => "eventtimeline",
        }
    }
}

impl From<KnownPackaging> for Packaging {
    fn from(packaging: KnownPackaging) -> Self {
        Self::Known(packaging)
    }
}

impl Packaging {
    /// The string `serde_json` writes for this packaging.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Known(packaging) => packaging.as_str(),
            Self::Other(value) => value,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KnownTrackRole {
    AudioDescription,
    Video,
    Audio,
    MediaTimeline,
    EventTimeline,
    Caption,
    Subtitle,
    SignLanguage,
    Data,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TrackRole {
    Known(KnownTrackRole),
    Other(String),
}

impl KnownTrackRole {
    fn as_str(&self) -> &'static str {
        match self {
            Self::AudioDescription => "audiodescription",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::MediaTimeline => "mediatimeline",
            Self::EventTimeline => "eventtimeline",
            Self::Caption => "caption",
            Self::Subtitle => "subtitle",
            Self::SignLanguage => "signlanguage",
            Self::Data => "data",
        }
    }
}

impl From<KnownTrackRole> for TrackRole {
    fn from(role: KnownTrackRole) -> Self {
        Self::Known(role)
    }
}

impl TrackRole {
    /// The string `serde_json` writes for this role.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Known(role) => role.as_str(),
            Self::Other(value) => value,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmaf_packaging_serializes_to_the_cmsf_value() {
        // Arrange
        let packaging = Packaging::Known(KnownPackaging::Cmaf);

        // Act
        let json = serde_json::to_string(&packaging).unwrap();

        // Assert
        assert_eq!(json, "\"cmaf\"");
        assert_eq!(serde_json::from_str::<Packaging>(&json).unwrap(), packaging);
    }

    #[test]
    fn as_str_is_the_string_serde_writes() {
        // Arrange
        let roles = [
            TrackRole::Known(KnownTrackRole::AudioDescription),
            TrackRole::Known(KnownTrackRole::Video),
            TrackRole::Known(KnownTrackRole::Audio),
            TrackRole::Known(KnownTrackRole::MediaTimeline),
            TrackRole::Known(KnownTrackRole::EventTimeline),
            TrackRole::Known(KnownTrackRole::Caption),
            TrackRole::Known(KnownTrackRole::Subtitle),
            TrackRole::Known(KnownTrackRole::SignLanguage),
            TrackRole::Known(KnownTrackRole::Data),
            TrackRole::Other("slideshow".to_string()),
        ];
        let packagings = [
            Packaging::Known(KnownPackaging::Loc),
            Packaging::Known(KnownPackaging::Cmaf),
            Packaging::Known(KnownPackaging::MediaTimeline),
            Packaging::Known(KnownPackaging::EventTimeline),
            Packaging::Other("mpegts".to_string()),
        ];

        // Act / Assert
        for role in &roles {
            assert_eq!(serde_json::to_value(role).unwrap(), role.as_str());
        }
        for packaging in &packagings {
            assert_eq!(serde_json::to_value(packaging).unwrap(), packaging.as_str());
        }
    }
}
