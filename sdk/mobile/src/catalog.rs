use std::sync::Arc;

use moq_wasm::media::{
    BitratePreference as RustBitratePreference, Catalog as RustCatalog, CatalogTrack as RustTrack,
    TrackQuery as RustTrackQuery,
};

use crate::errors::{MoqError, catalog_parse_error};

/// One track of an MSF catalog (draft-ietf-moq-msf-02 §5.2), as flat fields.
#[derive(Debug, Clone, uniffi::Record)]
pub struct CatalogTrack {
    pub name: String,
    pub namespace: Option<String>,
    pub role: Option<String>,
    pub packaging: String,
    pub codec: Option<String>,
    pub mime_type: Option<String>,
    pub bitrate: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub framerate: Option<f64>,
    pub sample_rate: Option<u32>,
    pub channel_config: Option<String>,
    pub label: Option<String>,
    pub lang: Option<String>,
    pub render_group: Option<u64>,
    pub alt_group: Option<u64>,
    pub is_live: bool,
    pub datagram: bool,
}

impl From<&RustTrack> for CatalogTrack {
    fn from(track: &RustTrack) -> Self {
        Self {
            name: track.name.clone(),
            namespace: track.namespace.clone(),
            role: track.role.as_ref().map(|role| role.as_str().to_string()),
            packaging: track.packaging.as_str().to_string(),
            codec: track.codec.clone(),
            mime_type: track.mime_type.clone(),
            bitrate: track.bitrate,
            width: track.width,
            height: track.height,
            framerate: track.framerate,
            sample_rate: track.sample_rate,
            channel_config: track.channel_config.clone(),
            label: track.label.clone(),
            lang: track.lang.clone(),
            render_group: track.render_group,
            alt_group: track.alt_group,
            is_live: track.is_live,
            datagram: track.datagram,
        }
    }
}

/// Which bitrate `Catalog::select` picks.
#[derive(Debug, Clone, Copy, uniffi::Enum)]
pub enum BitratePreference {
    Lowest,
    Highest,
}

/// The catalog query `Catalog::select` matches.
#[derive(Debug, Clone, uniffi::Record)]
pub struct TrackQuery {
    #[uniffi(default = None)]
    pub role: Option<String>,
    #[uniffi(default = None)]
    pub packaging: Option<String>,
    #[uniffi(default = None)]
    pub codec: Option<String>,
    #[uniffi(default = None)]
    pub prefer: Option<BitratePreference>,
}

/// An independent draft-ietf-moq-msf-02 catalog (§5).
#[derive(uniffi::Object)]
pub struct Catalog {
    inner: RustCatalog,
}

impl Catalog {
    pub(crate) fn from_rust(catalog: RustCatalog) -> Self {
        Self { inner: catalog }
    }
}

#[uniffi::export]
impl Catalog {
    /// Parses an MSF catalog.
    #[uniffi::constructor(name = "parse")]
    pub fn parse(payload: Vec<u8>) -> Result<Arc<Self>, MoqError> {
        RustCatalog::parse(&payload)
            .map(|catalog| Arc::new(Self { inner: catalog }))
            .map_err(catalog_parse_error)
    }

    /// Every track in catalog order.
    pub fn tracks(&self) -> Vec<CatalogTrack> {
        self.inner.tracks().iter().map(CatalogTrack::from).collect()
    }

    /// The first matching track, or the lowest or highest bitrate among them.
    pub fn select(&self, query: TrackQuery) -> Option<CatalogTrack> {
        let prefer = query.prefer.map(|prefer| match prefer {
            BitratePreference::Lowest => RustBitratePreference::Lowest,
            BitratePreference::Highest => RustBitratePreference::Highest,
        });
        let query = RustTrackQuery {
            role: query.role.as_deref(),
            packaging: query.packaging.as_deref(),
            codec: query.codec.as_deref(),
            prefer,
        };
        self.inner.select(&query).map(CatalogTrack::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video_catalog() -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "version": "draft-02",
            "tracks": [
                {
                    "name": "video_low",
                    "packaging": "loc",
                    "role": "video",
                    "codec": "avc1.42e01e",
                    "isLive": true,
                    "bitrate": 300_000,
                    "width": 640,
                    "height": 360,
                    "framerate": 30.0
                },
                {
                    "name": "video",
                    "packaging": "loc",
                    "role": "video",
                    "codec": "avc1.42e01f",
                    "isLive": true,
                    "bitrate": 2_000_000,
                    "width": 1280,
                    "height": 720,
                    "framerate": 30.0
                }
            ]
        }))
        .unwrap()
    }

    #[test]
    fn select_picks_the_first_match_or_the_preferred_bitrate() {
        // Arrange
        let catalog = Catalog::parse(video_catalog()).unwrap();
        let query = |prefer| TrackQuery {
            role: Some("video".into()),
            packaging: Some("loc".into()),
            codec: Some("avc1".into()),
            prefer,
        };

        // Act
        let first = catalog.select(query(None)).unwrap();
        let lowest = catalog
            .select(query(Some(BitratePreference::Lowest)))
            .unwrap();
        let highest = catalog
            .select(query(Some(BitratePreference::Highest)))
            .unwrap();

        // Assert
        assert_eq!(catalog.tracks().len(), 2);
        assert_eq!(first.name, "video_low");
        assert_eq!(lowest.name, "video_low");
        assert_eq!(highest.name, "video");
        assert_eq!(
            (highest.width, highest.height, highest.framerate),
            (Some(1280), Some(720), Some(30.0))
        );
    }
}
