use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Result, ensure};
use broadcast::selection;
use bytes::Bytes;
use moqt::object::{ExtensionHeaders, ForwardingPreference, Location, Object, ObjectStatus};
use msf::{
    CATALOG_TRACK_NAME, Catalog, Dependency, InitData, KnownInitDataType, KnownPackaging,
    KnownTrackRole, MediaTimelineRecord, Packaging, Track,
};
use serde_json::Value;

use crate::{
    archive_reader::{StoredRecording, StoredTrack},
    recorder::Content,
    recording_clock::MICROS_PER_MILLI,
    transcript::{self, TRANSCRIPT_TRACK_NAME},
};

const TRANSCRIPT_EVENT_TYPE: &str = "io.skyway.research.moqt.transcript.v1";

const BUILT_LOCATION: Location = Location {
    group_id: 0,
    object_id: 0,
};

pub(crate) struct BuiltTrack {
    pub(crate) namespace: String,
    pub(crate) name: String,
    pub(crate) object: Object,
}

impl BuiltTrack {
    fn new(namespace: &str, name: &str, payload: Vec<u8>) -> Self {
        Self {
            namespace: namespace.to_string(),
            name: name.to_string(),
            object: Object {
                location: BUILT_LOCATION,
                // Subgroup 0, as draft-ietf-moq-msf-02 §5 requires of a catalog object.
                forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
                publisher_priority: 0,
                status: ObjectStatus::Normal,
                extension_headers: ExtensionHeaders::default(),
                payload: Bytes::from(payload),
                ends_group: false,
            },
        }
    }
}

/// Builds the tracks from the stored objects alone, so every replay serves the
/// same bytes at the same location
/// (draft-ietf-moq-transport-14 §2.1).
pub(crate) async fn build_tracks(recording: &StoredRecording) -> Result<Vec<BuiltTrack>> {
    let mut transcripts = transcripts(recording).await?;
    let mut built = Vec::new();
    let mut left_out = false;
    for namespace in recording.namespaces() {
        let transcript = transcripts.remove(namespace).unwrap_or_default();
        match namespace_tracks(recording, namespace, transcript).await? {
            Some(tracks) => built.extend(tracks),
            None => left_out = true,
        }
    }
    ensure!(
        !built.is_empty() || !left_out,
        "nothing can be replayed: a catalog track is too large to read or cannot be parsed"
    );
    Ok(built)
}

async fn namespace_tracks(
    recording: &StoredRecording,
    namespace: &str,
    transcript: Vec<Value>,
) -> Result<Option<Vec<BuiltTrack>>> {
    let stored = recording.namespace_tracks(namespace);
    let Some(catalogs) = recording.catalogs(&stored).await? else {
        return Ok(None);
    };
    let mut names: Vec<&str> = stored
        .iter()
        .map(|track| track.name.as_str())
        .filter(|name| *name != CATALOG_TRACK_NAME)
        .collect();
    let recorded = names.clone();
    for timeline in catalogs
        .iter()
        .flat_map(|catalog| selection::media_timelines(catalog, &recorded))
    {
        if !names.contains(&timeline.name.as_str()) {
            names.push(&timeline.name);
        }
    }
    let mut listed = listed_tracks(&catalogs, &names);
    // A broadcast of event timelines alone, such as a participant who only
    // chats, replays them on the recording's media time without media.
    if !listed.tracks.iter().any(|track| {
        matches!(
            track.packaging,
            Packaging::Known(KnownPackaging::Loc | KnownPackaging::EventTimeline)
        )
    }) {
        return Ok(Some(Vec::new()));
    }
    let stored_track = |name: &str| {
        stored
            .iter()
            .find(|track| track.name == name)
            .map(AsRef::as_ref)
    };
    let mut built = Vec::new();
    for timeline in listed
        .tracks
        .iter()
        .filter(|track| track.packaging == Packaging::Known(KnownPackaging::MediaTimeline))
    {
        let tracks = timeline
            .dependencies(&listed.tracks)
            .filter_map(|track| stored_track(&track.name));
        let records = recorded_timeline(tracks)?;
        built.push(BuiltTrack::new(
            namespace,
            &timeline.name,
            serde_json::to_vec(&records)?,
        ));
    }
    let duration_ms = span(
        listed
            .tracks
            .iter()
            .filter(|track| track.packaging == Packaging::Known(KnownPackaging::Loc))
            .filter_map(|track| stored_track(&track.name)?.timestamp_range_us()),
    )
    .map(|(first_us, last_us)| (last_us - first_us) / MICROS_PER_MILLI);
    let has_audio = listed
        .tracks
        .iter()
        .any(|track| track.has_role(KnownTrackRole::Audio));
    if !transcript.is_empty() && has_audio {
        listed.tracks.push(transcript_track());
        built.push(BuiltTrack::new(
            namespace,
            TRANSCRIPT_TRACK_NAME,
            serde_json::to_vec(&transcript)?,
        ));
    }
    let media_timelines: Vec<Dependency> = listed
        .tracks
        .iter()
        .filter(|track| track.packaging == Packaging::Known(KnownPackaging::MediaTimeline))
        .map(|track| Dependency::TrackName(track.name.clone()))
        .collect();
    for track in &mut listed.tracks {
        if track.packaging == Packaging::Known(KnownPackaging::EventTimeline) {
            // Its records are indexed by media time, which the media
            // timelines map (§8.3).
            track.depends = (!media_timelines.is_empty()).then(|| media_timelines.clone());
        }
        track.is_live = false;
        track.track_duration = duration_ms;
        // Without it each track inherits the replay namespace (§5.2.2).
        track.namespace = None;
        // Ignored once a track is not live (§5.2.9).
        track.target_latency = None;
    }
    let catalog = Catalog {
        generated_at: None,
        is_complete: Some(true),
        init_data_list: (!listed.init_data.is_empty()).then_some(listed.init_data),
        ..Catalog::new(listed.tracks, 0)
    };
    built.push(BuiltTrack::new(
        namespace,
        CATALOG_TRACK_NAME,
        catalog.to_json(),
    ));
    tracing::debug!(
        track_namespace = namespace,
        tracks = built.len(),
        "replay catalog, media timelines and transcript built"
    );
    Ok(Some(built))
}

async fn transcripts(recording: &StoredRecording) -> Result<HashMap<&str, Vec<Value>>> {
    // The replay is served without a transcript that is too large to read or
    // cannot be parsed.
    let records = transcript::records(recording).await?.unwrap_or_default();
    let sessions: Vec<(&str, String, (u64, u64))> = recording
        .namespaces()
        .into_iter()
        .filter_map(|namespace| {
            let tracks = recording.namespace_tracks(namespace);
            let first = tracks
                .first()
                .filter(|track| track.content == Content::Camera)?;
            let recorded = span(tracks.iter().filter_map(|track| track.timestamp_range_us()))?;
            Some((namespace, first.source_namespace.clone(), recorded))
        })
        .collect();
    let mut split: HashMap<&str, Vec<Value>> = HashMap::new();
    for (m, record) in records {
        let Some(speaker) = record["data"]["speaker"].as_str() else {
            continue;
        };
        let member = format!("{}/{speaker}", recording.room);
        let m_us = m.saturating_mul(MICROS_PER_MILLI);
        let nearest = sessions
            .iter()
            .filter(|(_, source, _)| source == &member)
            .map(|session| {
                let (start, end) = session.2;
                (
                    start.saturating_sub(m_us).max(m_us.saturating_sub(end)),
                    session,
                )
            })
            .min_by_key(|(distance, _)| *distance);
        if let Some((distance, (namespace, _, _))) = nearest
            && distance <= 1_000 * MICROS_PER_MILLI
        {
            split.entry(namespace).or_default().push(record);
        }
    }
    Ok(split)
}

fn transcript_track() -> Track {
    let mut track = Track::new(TRANSCRIPT_TRACK_NAME, KnownPackaging::EventTimeline, false);
    track.event_type = Some(TRANSCRIPT_EVENT_TYPE.to_string());
    track.role = Some(KnownTrackRole::Subtitle.into());
    track.label = Some("Transcript".to_string());
    track.mime_type = Some("application/json".to_string());
    track
}

struct Listed {
    tracks: Vec<Track>,
    init_data: Vec<InitData>,
}

fn listed_tracks(catalogs: &[Catalog], names: &[&str]) -> Listed {
    let described = |name: &str| {
        catalogs.iter().rev().find_map(|catalog| {
            let track = catalog.tracks.iter().find(|track| track.name == name)?;
            Some((catalog, track))
        })
    };
    let listed: Vec<(&Catalog, &Track)> = names.iter().filter_map(|name| described(name)).collect();
    let listed_names: Vec<&str> = listed
        .iter()
        .map(|(_, track)| track.name.as_str())
        .collect();
    let render_group = listed
        .iter()
        .find(|(_, track)| track.packaging == Packaging::Known(KnownPackaging::Loc))
        .and_then(|(_, track)| track.render_group);
    let mut init_data: Vec<InitData> = Vec::new();
    let mut tracks: Vec<Track> = listed
        .iter()
        .map(|(catalog, track)| {
            let mut track = (*track).clone();
            if track.depends.is_some() {
                let named: BTreeSet<&str> = catalogs
                    .iter()
                    .flat_map(|catalog| {
                        let tracks = catalog.tracks.as_slice();
                        tracks
                            .iter()
                            .filter(|other| other.name == track.name)
                            .flat_map(move |other| other.dependencies(tracks))
                    })
                    .map(|dependency| dependency.name.as_str())
                    .collect();
                track.depends = Some(
                    listed_names
                        .iter()
                        .filter(|name| named.contains(*name))
                        .map(|name| Dependency::from(*name))
                        .collect(),
                );
            }
            if track.packaging == Packaging::Known(KnownPackaging::Loc) {
                track.render_group = render_group;
            }
            if let (Some(id), Some(data)) = (&track.init_ref, catalog.init_data(&track))
                && !init_data.iter().any(|entry| entry.id == *id)
            {
                init_data.push(InitData {
                    id: id.clone(),
                    r#type: KnownInitDataType::Inline.into(),
                    data: data.to_string(),
                });
            }
            track
        })
        .collect();
    let named_tracks = tracks.clone();
    for track in &mut tracks {
        if let Some(depends) = &track.depends {
            let names = depends
                .iter()
                .filter_map(|dependency| match dependency {
                    Dependency::TrackName(name) => Some(name.clone()),
                    Dependency::RenderGroup(_) => None,
                })
                .collect();
            track.depends = Some(Dependency::on_tracks(&named_tracks, names));
        }
    }
    Listed { tracks, init_data }
}

/// The presentation time is floored to milliseconds and the wallclock is 0,
/// as draft-ietf-moq-msf-02 §7.1.1 asks of VOD.
fn recorded_timeline<'a>(
    tracks: impl Iterator<Item = &'a StoredTrack>,
) -> Result<Vec<MediaTimelineRecord>> {
    let mut starts: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
    for track in tracks {
        for (group_id, start) in track.group_starts()? {
            let Some(timestamp_us) = start.timestamp_us else {
                continue;
            };
            let earliest = starts
                .entry(group_id)
                .or_insert((timestamp_us, start.object_id));
            if timestamp_us < earliest.0 {
                *earliest = (timestamp_us, start.object_id);
            }
        }
    }
    let mut records: Vec<MediaTimelineRecord> = starts
        .into_iter()
        .map(|(group_id, (timestamp_us, object_id))| {
            MediaTimelineRecord::new(timestamp_us / MICROS_PER_MILLI, group_id, object_id, 0)
        })
        .collect();
    records.sort_by_key(|record| (record.presentation_time_ms(), record.location()));
    Ok(records)
}

fn span(ranges: impl Iterator<Item = (u64, u64)>) -> Option<(u64, u64)> {
    ranges.reduce(|(first, last), (start, end)| (first.min(start), last.max(end)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        test_support::{
            oversized_catalog_archive, recorded_audio_archive, recorded_camera, recorded_meeting,
            recorded_meeting_with_store, room_record_key, stored_object, stored_recording,
            stored_room, transcript_record,
        },
        transcript::{Transcript, TranscriptSegment},
    };
    use serde_json::json;

    fn track(name: &str, packaging: KnownPackaging) -> Track {
        Track::new(name, packaging, true)
    }

    fn with_render_group_depends(mut track: Track, render_group: u64) -> Track {
        track.depends = Some(vec![Dependency::RenderGroup(render_group)]);
        track
    }

    fn in_source(mut track: Track, render_group: u64) -> Track {
        track.render_group = Some(render_group);
        track
    }

    fn record(presentation_ms: u64, group_id: u64, encoded_at_ms: u64) -> MediaTimelineRecord {
        MediaTimelineRecord::new(presentation_ms, group_id, 0, encoded_at_ms)
    }

    #[test]
    fn lists_each_stored_track_as_the_last_catalog_describing_it() {
        // Arrange: the audio left the catalog before the end, and the camera's renderGroup changed with it, which the media timeline follows
        let mut audio = in_source(track("audio", KnownPackaging::Loc), 1);
        audio.codec = Some("mp4a.40.2".to_string());
        let init_data = audio.set_inline_init_data("ERA=".to_string());
        let mut first = Catalog::new(
            vec![
                in_source(track("video", KnownPackaging::Loc), 1),
                audio,
                with_render_group_depends(
                    track("video_timeline", KnownPackaging::MediaTimeline),
                    1,
                ),
            ],
            1,
        );
        first.init_data_list = Some(vec![init_data.clone()]);
        let mut video = in_source(track("video", KnownPackaging::Loc), 2);
        video.height = Some(720);
        let last = Catalog::new(
            vec![
                in_source(track("screen", KnownPackaging::Loc), 1),
                video,
                with_render_group_depends(
                    track("video_timeline", KnownPackaging::MediaTimeline),
                    2,
                ),
            ],
            2,
        );

        // Act
        let listed = listed_tracks(
            &[first, last],
            &["video", "audio", "video_timeline", "transcript"],
        );

        // Assert: the stored transcript is described by no catalog
        let names: Vec<&str> = listed
            .tracks
            .iter()
            .map(|track| track.name.as_str())
            .collect();
        assert_eq!(names, ["video", "audio", "video_timeline"]);
        assert_eq!(listed.tracks[0].height, Some(720));
        assert_eq!(listed.tracks[0].render_group, listed.tracks[1].render_group);
        assert_eq!(
            listed.tracks[2].depends,
            Some(vec![Dependency::RenderGroup(
                listed.tracks[0].render_group.unwrap()
            )])
        );
        assert_eq!(listed.init_data, [init_data]);
    }

    #[tokio::test]
    async fn builds_a_complete_vod_catalog_and_a_timeline_of_the_stored_groups() {
        // Arrange
        let recording = recorded_camera().await;

        // Act
        let built = build_tracks(&recording).await.unwrap();

        // Assert
        let names: Vec<&str> = built.iter().map(|track| track.name.as_str()).collect();
        assert_eq!(names, ["video_timeline", "catalog"]);
        let catalog: Catalog = serde_json::from_slice(&built[1].object.payload).unwrap();
        assert_eq!(
            (catalog.is_complete, catalog.generated_at),
            (Some(true), None)
        );
        let tracks = catalog.tracks;
        for track in &tracks {
            assert!(!track.is_live, "{}", track.name);
            assert_eq!(track.track_duration, Some(2_000), "{}", track.name);
            assert_eq!(track.namespace, None, "{}", track.name);
            assert_eq!(track.target_latency, None, "{}", track.name);
        }
        assert_eq!(tracks[1].depends, Some(vec![Dependency::RenderGroup(1)]));
        let timeline: Vec<MediaTimelineRecord> =
            serde_json::from_slice(&built[0].object.payload).unwrap();
        assert_eq!(
            timeline,
            [record(0, 10, 0), record(1_000, 11, 0), record(2_000, 12, 0)]
        );
        assert!(
            built
                .iter()
                .all(|track| track.object.location == BUILT_LOCATION)
        );
    }

    #[test]
    fn a_timeline_of_several_tracks_starts_each_group_at_its_earliest_first_object() {
        // Arrange: the audio of group 5 starts before its video, and group 6 has no audio
        let track = |name: &str, groups: serde_json::Value| StoredTrack {
            namespace: "anon/room/recordings/r/alice/camera/0".to_string(),
            source_namespace: "anon/room/alice".to_string(),
            content: Content::Camera,
            name: name.to_string(),
            chunks: vec![json!({ "groups": groups })],
            first: Location {
                group_id: 5,
                object_id: 0,
            },
            last: Location {
                group_id: 6,
                object_id: 0,
            },
        };
        let video = track(
            "video",
            json!([
                { "group": "5", "object": "0", "timestamp_us": "1020000" },
                { "group": "6", "object": "0", "timestamp_us": "2000000" },
            ]),
        );
        let audio = track(
            "audio",
            json!([{ "group": "5", "object": "2", "timestamp_us": "1000999" }]),
        );

        // Act
        let timeline = recorded_timeline([&video, &audio].into_iter()).unwrap();

        // Assert: presentation times are floored to milliseconds
        assert_eq!(
            timeline,
            [
                MediaTimelineRecord::new(1_000, 5, 2, 0),
                MediaTimelineRecord::new(2_000, 6, 0, 0)
            ]
        );
    }

    #[tokio::test]
    async fn leaves_out_a_participant_whose_catalog_is_too_large() {
        // Arrange
        let (_, recording) = stored_room(vec![
            ("anon/room/alice", vec![recorded_audio_archive(0)]),
            ("anon/room/mallory", vec![oversized_catalog_archive()]),
        ])
        .await;
        let (_, alone) = stored_room(vec![(
            "anon/room/mallory",
            vec![oversized_catalog_archive()],
        )])
        .await;

        // Act
        let built = build_tracks(&recording).await;
        let nothing = build_tracks(&alone).await.map(|built| built.len());

        // Assert: the others replay; a replay of nothing is an error
        let built = built.unwrap();
        assert!(!built.is_empty());
        assert!(built.iter().all(|track| track.namespace.contains("alice")));
        assert!(nothing.unwrap_err().to_string().contains("too large"));
    }

    #[tokio::test]
    async fn builds_nothing_for_a_namespace_that_recorded_its_catalog_alone() {
        // Arrange: a screen share archive of a participant who never shared their screen
        let catalog = Catalog::new(vec![track("screenshare", KnownPackaging::Loc)], 1);
        let (_store, recording) = stored_recording(vec![(
            CATALOG_TRACK_NAME,
            vec![stored_object(0, 0, catalog.to_json())],
        )])
        .await;

        // Act
        let built = build_tracks(&recording).await.unwrap();

        // Assert
        assert!(built.is_empty());
    }

    #[tokio::test]
    async fn builds_a_catalog_of_the_event_timelines_of_a_namespace_without_media() {
        // Arrange: a participant who only chats, with a camera offered but never sent
        let mut chat = track("chat", KnownPackaging::EventTimeline);
        chat.event_type = Some("chat".to_string());
        let catalog = Catalog::new(vec![track("video", KnownPackaging::Loc), chat], 1);
        let (_store, recording) = stored_recording(vec![
            (
                CATALOG_TRACK_NAME,
                vec![stored_object(0, 0, catalog.to_json())],
            ),
            (
                "chat",
                vec![stored_object(0, 0, br#"[{"M":1500,"data":{}}]"#.to_vec())],
            ),
        ])
        .await;

        // Act
        let built = build_tracks(&recording).await.unwrap();

        // Assert: no media time to depend on and no media to give a duration
        let names: Vec<&str> = built.iter().map(|track| track.name.as_str()).collect();
        assert_eq!(names, ["catalog"]);
        let catalog: Catalog = serde_json::from_slice(&built[0].object.payload).unwrap();
        assert_eq!(catalog.is_complete, Some(true));
        let [chat] = catalog.tracks.as_slice() else {
            panic!("{:?}", catalog.tracks);
        };
        assert_eq!(chat.name, "chat");
        assert!(!chat.is_live);
        assert_eq!(
            (chat.track_duration, &chat.depends, &chat.namespace),
            (None, &None, &None)
        );
    }

    #[tokio::test]
    async fn another_replay_of_the_recording_builds_the_same_bytes() {
        // Arrange
        let transcript = || {
            vec![
                json!([]),
                json!([transcript_record(1_500, "alice")]),
                json!([transcript_record(1_000, "alice")]),
            ]
        };
        let recordings = [
            (recorded_camera().await, recorded_camera().await),
            (
                recorded_meeting(transcript()).await,
                recorded_meeting(transcript()).await,
            ),
        ];

        for (first, second) in recordings {
            // Act
            let built = build_tracks(&first).await.unwrap();
            let again = build_tracks(&second).await.unwrap();

            // Assert
            let objects = |tracks: &[BuiltTrack]| -> Vec<(String, Object)> {
                tracks
                    .iter()
                    .map(|track| (track.namespace.clone(), track.object.clone()))
                    .collect()
            };
            assert_eq!(objects(&built), objects(&again));
        }
    }

    const ALICE_FIRST: &str = "anon/room/recordings/id/alice/camera/0";
    const ALICE_SECOND: &str = "anon/room/recordings/id/alice/camera/1";

    fn transcript_in(built: &[BuiltTrack], namespace: &str) -> Option<Vec<Value>> {
        let track = built
            .iter()
            .find(|track| track.namespace == namespace && track.name == "transcript")?;
        Some(serde_json::from_slice(&track.object.payload).unwrap())
    }

    #[tokio::test]
    async fn puts_each_record_in_the_speakers_session_whose_media_covers_it() {
        // Arrange: records out of order across objects, one stored twice
        let recording = recorded_meeting(vec![
            json!([]),
            json!([transcript_record(1_500, "alice")]),
            json!([transcript_record(11_000, "alice")]),
            json!([transcript_record(1_000, "alice")]),
            json!([transcript_record(1_000, "alice")]),
        ])
        .await;

        // Act
        let built = build_tracks(&recording).await.unwrap();

        // Assert
        assert_eq!(
            transcript_in(&built, ALICE_FIRST),
            Some(vec![
                transcript_record(1_000, "alice"),
                transcript_record(1_500, "alice"),
            ])
        );
        assert_eq!(
            transcript_in(&built, ALICE_SECOND),
            Some(vec![transcript_record(11_000, "alice")])
        );
        let transcript = built
            .iter()
            .find(|track| track.name == "transcript")
            .unwrap();
        assert_eq!(transcript.object.location, BUILT_LOCATION);
    }

    #[tokio::test]
    async fn leaves_out_records_of_no_participant_no_session_or_no_audio() {
        // Arrange: alice between her sessions, bob without a microphone,
        // carol never joined, the transcriber's own notice
        let recording = recorded_meeting(vec![json!([
            transcript_record(5_000, "alice"),
            transcript_record(1_000, "bob"),
            transcript_record(1_000, "carol"),
            transcript_record(1_000, "transcriber"),
        ])])
        .await;

        // Act
        let built = build_tracks(&recording).await.unwrap();

        // Assert
        assert!(built.iter().all(|track| track.name != "transcript"));
    }

    #[tokio::test]
    async fn serves_the_batch_transcript_instead_of_the_live_transcriber() {
        // Arrange: live transcriber records and a batch transcript covering both sessions
        let (store, recording) =
            recorded_meeting_with_store(vec![json!([transcript_record(1_000, "alice")])]).await;
        store
            .write_transcript(
                &room_record_key(),
                &Transcript {
                    version: 1,
                    asr: "cohere-transcribe-2".to_string(),
                    origin_unix_us: 0,
                    segments: vec![
                        TranscriptSegment {
                            speaker: "anon/room/alice".to_string(),
                            start_ms: 2_000,
                            end_ms: 3_000,
                            text: "batch one".to_string(),
                        },
                        TranscriptSegment {
                            speaker: "anon/room/alice".to_string(),
                            start_ms: 11_000,
                            end_ms: 12_000,
                            text: "batch two".to_string(),
                        },
                    ],
                },
            )
            .await
            .unwrap();

        // Act
        let built = build_tracks(&recording).await.unwrap();

        // Assert: the transcript track carries the batch records in the live shape, without the live record
        let batch =
            |m: u64, text: &str| json!({ "M": m, "data": { "speaker": "alice", "text": text } });
        assert_eq!(
            transcript_in(&built, ALICE_FIRST),
            Some(vec![batch(2_000, "batch one")])
        );
        assert_eq!(
            transcript_in(&built, ALICE_SECOND),
            Some(vec![batch(11_000, "batch two")])
        );
    }

    #[tokio::test]
    async fn serves_the_batch_transcript_of_a_member_below_the_room() {
        // Arrange: a member published two levels below the room, with a batch transcript
        let (store, recording) = stored_room(vec![(
            "anon/room/site/alice",
            vec![recorded_audio_archive(0)],
        )])
        .await;
        store
            .write_transcript(
                &room_record_key(),
                &Transcript {
                    version: 1,
                    asr: "cohere-transcribe-2".to_string(),
                    origin_unix_us: 0,
                    segments: vec![TranscriptSegment {
                        speaker: "anon/room/site/alice".to_string(),
                        start_ms: 1_500,
                        end_ms: 1_800,
                        text: "deep".to_string(),
                    }],
                },
            )
            .await
            .unwrap();

        // Act
        let built = build_tracks(&recording).await.unwrap();

        // Assert: the transcript is served under site/alice with the speaker below the room
        assert_eq!(
            transcript_in(&built, "anon/room/recordings/id/site/alice/camera/0"),
            Some(vec![json!({
                "M": 1_500,
                "data": { "speaker": "site/alice", "text": "deep" },
            })])
        );
    }

    #[tokio::test]
    async fn attaches_a_caption_just_before_a_sessions_first_timestamp() {
        // Arrange: alice's first stored audio starts at 1,400,000 us and a caption rounds to 1,399 ms
        let (store, recording) =
            stored_room(vec![("anon/room/alice", vec![recorded_audio_archive(0)])]).await;
        store
            .write_transcript(
                &room_record_key(),
                &Transcript {
                    version: 1,
                    asr: "cohere-transcribe-2".to_string(),
                    origin_unix_us: 0,
                    segments: vec![TranscriptSegment {
                        speaker: "anon/room/alice".to_string(),
                        start_ms: 1_399,
                        end_ms: 1_800,
                        text: "first".to_string(),
                    }],
                },
            )
            .await
            .unwrap();

        // Act
        let built = build_tracks(&recording).await.unwrap();

        // Assert: the caption belongs to alice's first session
        assert_eq!(
            transcript_in(&built, ALICE_FIRST),
            Some(vec![json!({
                "M": 1_399,
                "data": { "speaker": "alice", "text": "first" },
            })])
        );
    }

    #[tokio::test]
    async fn lists_a_participants_transcript_as_a_subtitle_timeline_on_their_media_timeline() {
        // Arrange
        let recording = recorded_meeting(vec![json!([transcript_record(1_000, "alice")])]).await;

        // Act
        let built = build_tracks(&recording).await.unwrap();

        // Assert: the transcript and every other track last as long as the session's media
        let catalog = built
            .iter()
            .find(|track| track.namespace == ALICE_FIRST && track.name == CATALOG_TRACK_NAME)
            .unwrap();
        let catalog: Catalog = serde_json::from_slice(&catalog.object.payload).unwrap();
        let tracks = catalog.tracks;
        let mut transcript = Track::new("transcript", KnownPackaging::EventTimeline, false);
        transcript.event_type = Some("io.skyway.research.moqt.transcript.v1".to_string());
        transcript.role = Some(KnownTrackRole::Subtitle.into());
        transcript.label = Some("Transcript".to_string());
        transcript.depends = Some(vec!["video_timeline".into()]);
        transcript.mime_type = Some("application/json".to_string());
        transcript.track_duration = Some(2_000);
        assert_eq!(tracks.last(), Some(&transcript));
        assert!(
            tracks
                .iter()
                .all(|track| track.track_duration == Some(2_000))
        );
    }
}
