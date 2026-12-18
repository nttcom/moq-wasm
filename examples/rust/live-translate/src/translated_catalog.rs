use moq_wasm::media::{
    Catalog, CatalogTrack as Track, KnownPackaging, KnownTrackRole, Packaging, TrackRole,
};

use crate::{
    opus_codec::TRANSLATED_BITRATE,
    target_language::{SOURCE_TEXT_TRACK, TARGET_LANGUAGES},
};

const SOURCE_LANGUAGE: &str = "ja";
const LANGUAGE_ALT_GROUP: u64 = 1;
const TEXT_ALT_GROUP: u64 = 2;
/// A transcript object is JSON `{"text": "...", "final": bool}`.
const TEXT_MIME_TYPE: &str = "application/json";

pub(crate) fn source_audio_track(source: &Catalog) -> Option<&Track> {
    loc_tracks(source)
        .filter(|track| is_opus_audio(track))
        .max_by_key(|track| track.bitrate.unwrap_or(0))
}

/// `translating` lists `text_ja`, which only a running translation writes.
pub(crate) fn build_translated_catalog(
    source: &Catalog,
    source_namespace: &str,
    translating: bool,
) -> Option<Catalog> {
    let source_audio = source_audio_track(source)?;
    let video = source
        .tracks()
        .iter()
        .filter(|track| track.has_role(KnownTrackRole::Video))
        .map(|track| referencing(track, source_namespace));
    let original_audio = loc_tracks(source)
        .filter(|track| is_opus_audio(track))
        .map(|track| Track {
            lang: Some(SOURCE_LANGUAGE.to_string()),
            alt_group: Some(LANGUAGE_ALT_GROUP),
            ..referencing(track, source_namespace)
        });
    let translated = TARGET_LANGUAGES.iter().map(|language| Track {
        namespace: None,
        name: language.track_name(),
        label: Some(language.code.to_string()),
        lang: Some(language.code.to_string()),
        alt_group: Some(LANGUAGE_ALT_GROUP),
        bitrate: Some(u64::from(TRANSLATED_BITRATE)),
        init_ref: None,
        dred: false,
        ..source_audio.clone()
    });
    let texts = translating
        .then(|| (SOURCE_TEXT_TRACK.to_string(), SOURCE_LANGUAGE))
        .into_iter()
        .chain(
            TARGET_LANGUAGES
                .iter()
                .map(|language| (language.text_track_name(), language.code)),
        )
        .map(|(name, lang)| text_track(source_audio, name, lang));
    let tracks = video
        .chain(original_audio)
        .chain(translated)
        .chain(texts)
        .collect();
    Some(Catalog::new(tracks))
}

fn loc_tracks(catalog: &Catalog) -> impl Iterator<Item = &Track> {
    catalog
        .tracks()
        .iter()
        .filter(|track| track.packaging == Packaging::Known(KnownPackaging::Loc))
}

/// `lang` equals the audio track's, so a viewer pairs a transcript with its audio.
fn text_track(source_audio: &Track, name: String, lang: &str) -> Track {
    Track {
        namespace: None,
        name,
        packaging: Packaging::Known(KnownPackaging::Loc),
        role: Some(TrackRole::Known(KnownTrackRole::Subtitle)),
        label: Some(lang.to_string()),
        lang: Some(lang.to_string()),
        alt_group: Some(TEXT_ALT_GROUP),
        codec: None,
        mime_type: Some(TEXT_MIME_TYPE.to_string()),
        bitrate: None,
        sample_rate: None,
        channel_config: None,
        init_ref: None,
        dred: false,
        ..source_audio.clone()
    }
}

fn referencing(track: &Track, source_namespace: &str) -> Track {
    Track {
        namespace: Some(
            track
                .namespace
                .clone()
                .unwrap_or_else(|| source_namespace.to_string()),
        ),
        ..track.clone()
    }
}

fn is_opus_audio(track: &Track) -> bool {
    track.has_role(KnownTrackRole::Audio) && track.codec.as_deref() == Some("opus")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE_NAMESPACE: &str = "anon/live-translate/brave-otter";

    fn browser_publisher_catalog() -> Catalog {
        Catalog::parse(
            br#"{ "version": "draft-02", "tracks": [
              { "namespace": "anon/live-translate/brave-otter", "name": "video_720p", "packaging": "loc", "role": "video", "isLive": true, "codec": "avc1.640028", "bitrate": 2500000, "framerate": 30, "width": 1280, "height": 720 },
              { "namespace": "anon/live-translate/brave-otter", "name": "audio_64kbps", "packaging": "loc", "role": "audio", "isLive": true, "codec": "opus", "bitrate": 64000, "samplerate": 48000, "channelConfig": "mono" },
              { "namespace": "anon/live-translate/brave-otter", "name": "audio_128kbps", "packaging": "loc", "role": "audio", "isLive": true, "codec": "opus", "bitrate": 128000, "samplerate": 48000, "channelConfig": "mono", "io.skyway.research.moqt.dred": true }
            ]}"#,
        )
        .expect("valid catalog")
    }

    fn track<'a>(catalog: &'a Catalog, name: &str) -> &'a Track {
        catalog
            .tracks()
            .iter()
            .find(|track| track.name == name)
            .expect("track exists")
    }

    #[test]
    fn highest_bitrate_opus_track_is_the_translation_source() {
        // Arrange
        let source = browser_publisher_catalog();

        // Act
        let selected = source_audio_track(&source);

        // Assert
        assert_eq!(
            selected.map(|track| track.name.as_str()),
            Some("audio_128kbps")
        );
    }

    #[test]
    fn original_tracks_keep_pointing_at_the_broadcast_namespace() {
        // Arrange
        let source = browser_publisher_catalog();

        // Act
        let catalog =
            build_translated_catalog(&source, SOURCE_NAMESPACE, true).expect("source has audio");

        // Assert
        assert_eq!(
            track(&catalog, "video_720p").namespace.as_deref(),
            Some(SOURCE_NAMESPACE)
        );
        let original = track(&catalog, "audio_128kbps");
        assert_eq!(original.namespace.as_deref(), Some(SOURCE_NAMESPACE));
        assert_eq!(original.lang.as_deref(), Some("ja"));
        assert_eq!(original.alt_group, Some(1));
    }

    #[test]
    fn every_target_language_is_listed_in_the_translated_namespace() {
        // Arrange
        let source = browser_publisher_catalog();

        // Act
        let catalog =
            build_translated_catalog(&source, SOURCE_NAMESPACE, true).expect("source has audio");

        // Assert
        let english = track(&catalog, "audio_en");
        assert_eq!(english.namespace, None);
        assert_eq!(english.lang.as_deref(), Some("en"));
        assert_eq!(english.alt_group, Some(1));
        assert_eq!(english.codec.as_deref(), Some("opus"));
        assert_eq!(english.bitrate, Some(32_000));
        assert_eq!(
            catalog.tracks().len(),
            3 + TARGET_LANGUAGES.len() + 1 + TARGET_LANGUAGES.len()
        );
    }

    #[test]
    fn each_language_and_the_source_get_a_transcript_track() {
        // Arrange
        let source = browser_publisher_catalog();

        // Act
        let catalog =
            build_translated_catalog(&source, SOURCE_NAMESPACE, true).expect("source has audio");

        // Assert: text tracks are subtitles paired with the audio by lang, without audio fields
        let english = track(&catalog, "text_en");
        assert_eq!(
            english.role,
            Some(TrackRole::Known(KnownTrackRole::Subtitle))
        );
        assert_eq!(english.lang.as_deref(), Some("en"));
        assert_eq!(english.alt_group, Some(2));
        assert_eq!(english.mime_type.as_deref(), Some("application/json"));
        assert_eq!(english.codec, None);
        assert_eq!(english.bitrate, None);
        let japanese = track(&catalog, "text_ja");
        assert_eq!(japanese.lang.as_deref(), Some("ja"));
        assert_eq!(japanese.namespace, None);
    }

    #[test]
    fn the_source_transcript_is_listed_only_while_translating() {
        // Arrange
        let source = browser_publisher_catalog();

        // Act
        let [idle, translating] = [false, true].map(|translating| {
            build_translated_catalog(&source, SOURCE_NAMESPACE, translating)
                .expect("source has audio")
        });

        // Assert
        let names = |catalog: &Catalog| -> Vec<String> {
            catalog
                .tracks()
                .iter()
                .map(|track| track.name.clone())
                .collect()
        };
        assert!(!names(&idle).contains(&"text_ja".to_string()));
        assert!(names(&idle).contains(&"text_en".to_string()));
        assert!(names(&translating).contains(&"text_ja".to_string()));
    }

    #[test]
    fn reencoded_audio_and_transcripts_clear_the_source_dred_mark() {
        // Arrange
        let source = browser_publisher_catalog();

        // Act
        let catalog =
            build_translated_catalog(&source, SOURCE_NAMESPACE, true).expect("source has audio");

        // Assert: the original audio keeps DRED, but the re-encoded translation and transcripts do not
        assert!(track(&catalog, "audio_128kbps").dred);
        assert!(!track(&catalog, "audio_en").dred);
        assert!(!track(&catalog, "text_en").dred);
        assert!(!track(&catalog, "text_ja").dred);
    }

    #[test]
    fn catalog_without_opus_audio_has_nothing_to_translate() {
        // Arrange
        let source = Catalog::new(
            browser_publisher_catalog()
                .tracks()
                .iter()
                .filter(|track| track.has_role(KnownTrackRole::Video))
                .cloned()
                .collect(),
        );

        // Act / Assert
        assert!(build_translated_catalog(&source, SOURCE_NAMESPACE, true).is_none());
    }
}
