use std::{ops::Range, time::Duration};

use anyhow::{Context, Result, bail};
use futures_util::{StreamExt, TryStreamExt};
use mediapack::Timestamp;
use serde::Deserialize;
use transcode::EventSource;

use crate::{
    composite::{Kind, MemberFiles, events, placed_files},
    retry::{
        RetryBudget, RetryPolicy, delay_ms, fetch_identity_token, retry_after_seconds, retryable,
    },
    transcript::TranscriptSegment,
};

pub(crate) const SAMPLE_RATE: u32 = 16_000;
pub(crate) const LANGUAGE_ERROR: &str = "must be 2 lowercase ASCII letters";
const PIECE_SECONDS: usize = 9 * 60;
const QUIET_SEARCH_SECONDS: usize = 60;
const WINDOW_SECONDS: usize = 1;
const MAX_IN_FLIGHT: usize = 2;
const ASR_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CharTime {
    pub(crate) start_ms: u64,
    pub(crate) end_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cue {
    pub(crate) start_ms: u64,
    pub(crate) end_ms: u64,
    pub(crate) text: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Word {
    pub(crate) word: String,
    pub(crate) start: f64,
    pub(crate) end: f64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AsrResponse {
    pub(crate) text: String,
    #[serde(default)]
    pub(crate) words: Vec<Word>,
}

pub(crate) struct AsrClient {
    http: reqwest::Client,
    url: String,
    model: String,
    language: String,
    identity_token: bool,
}

impl AsrClient {
    pub(crate) fn new(url: &str, model: &str, language: &str, identity_token: bool) -> Self {
        Self {
            http: reqwest::Client::new(),
            url: url.trim_end_matches('/').to_string(),
            model: model.to_string(),
            language: language.to_string(),
            identity_token,
        }
    }

    async fn transcribe(&self, pcm: &[i16]) -> Result<AsrResponse> {
        let url = format!("{}/v1/audio/transcriptions", self.url);
        let mut retry = RetryBudget::new(RetryPolicy::STANDARD);
        loop {
            let token = if self.identity_token {
                Some(
                    fetch_identity_token(&self.http, &self.url, RetryPolicy::STANDARD)
                        .await
                        .context("cannot get an ID token for the ASR service")?,
                )
            } else {
                None
            };
            let response = match self.send(&url, pcm, token.as_deref()).await {
                Ok(response) => response,
                Err(error)
                    if error
                        .downcast_ref::<reqwest::Error>()
                        .is_some_and(retryable) =>
                {
                    let Some((attempt, delay)) = retry.next(None) else {
                        return Err(error);
                    };
                    tracing::warn!(
                        error = %format!("{error:#}"),
                        retry_delay_ms = delay_ms(delay),
                        attempt,
                        "retrying the ASR request"
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let status = response.status();
            if status.is_success() {
                let bytes = match response.bytes().await {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        let Some((attempt, delay)) = retry.next(None) else {
                            return Err(error).with_context(|| {
                                format!("cannot read the ASR response from {url}")
                            });
                        };
                        tracing::warn!(
                            error = %format!("{error:#}"),
                            retry_delay_ms = delay_ms(delay),
                            attempt,
                            "retrying the ASR request"
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                };
                return serde_json::from_slice(&bytes)
                    .with_context(|| format!("ASR service answered malformed JSON from {url}"));
            }
            let retry_after = retry_after_seconds(&response);
            let body = response.text().await.unwrap_or_default();
            if !matches!(
                status,
                reqwest::StatusCode::TOO_MANY_REQUESTS | reqwest::StatusCode::SERVICE_UNAVAILABLE
            ) {
                bail!("ASR service answered {status}: {body}");
            }
            let Some((attempt, delay)) = retry.next(retry_after) else {
                bail!("ASR service answered {status}: {body}");
            };
            tracing::warn!(
                http_status = status.as_u16(),
                retry_delay_ms = delay_ms(delay),
                attempt,
                "retrying the ASR request"
            );
            tokio::time::sleep(delay).await;
        }
    }

    async fn send(&self, url: &str, pcm: &[i16], token: Option<&str>) -> Result<reqwest::Response> {
        let file = reqwest::multipart::Part::bytes(wav(pcm, SAMPLE_RATE))
            .file_name("piece.wav")
            .mime_str("audio/wav")
            .context("invalid WAV content type")?;
        let form = reqwest::multipart::Form::new()
            .part("file", file)
            .text("model", self.model.clone())
            .text("language", self.language.clone())
            .text("response_format", "verbose_json")
            .text("timestamp_granularities[]", "word");
        let mut request = self.http.post(url).timeout(ASR_TIMEOUT).multipart(form);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        request
            .send()
            .await
            .with_context(|| format!("cannot reach {url}"))
    }
}

pub(crate) fn valid_language(language: &str) -> bool {
    let bytes = language.as_bytes();
    bytes.len() == 2 && bytes.iter().all(|byte| byte.is_ascii_lowercase())
}

/// Transcribes a member's camera audio on the room timeline starting at `origin`.
pub(crate) async fn transcribe_member(
    asr: &AsrClient,
    member: &MemberFiles,
    origin: Timestamp,
) -> Result<Vec<TranscriptSegment>> {
    let (_, audio) = placed_files(&member.files, origin).await?;
    let Some(audio) = events(audio, Kind::Audio) else {
        return Ok(Vec::new());
    };
    transcribe_events(asr, &member.namespace, audio).await
}

/// Transcribes a member's audio source whose timestamps are on the room
/// timeline, attributing every segment to `speaker`.
pub(crate) async fn transcribe_events(
    asr: &AsrClient,
    speaker: &str,
    audio: EventSource,
) -> Result<Vec<TranscriptSegment>> {
    let (pcm, ranges) = tokio::task::spawn_blocking(move || {
        let pcm = transcode::decode_pcm(audio, SAMPLE_RATE)?;
        let ranges = pieces(&pcm.samples, SAMPLE_RATE);
        Ok::<_, anyhow::Error>((pcm, ranges))
    })
    .await??;
    let speaker = speaker.to_string();
    let transcriptions = ranges.into_iter().map(|range| {
        let offset_ms = samples_to_ms(pcm.start.saturating_add(range.start as u64), SAMPLE_RATE);
        let pcm = &pcm.samples[range.clone()];
        let speaker = speaker.clone();
        async move {
            let response = asr.transcribe(pcm).await?;
            Ok::<_, anyhow::Error>(piece_segments(
                &speaker,
                &response.text,
                &response.words,
                offset_ms,
            ))
        }
    });
    let segments = futures_util::stream::iter(transcriptions)
        .buffer_unordered(MAX_IN_FLIGHT)
        .try_collect::<Vec<_>>()
        .await?;
    Ok(segments.into_iter().flatten().collect())
}

/// Consecutive pieces of at most 9 minutes, cut at the quietest 1 s window in
/// the last 60 s before the limit. All-zero pieces are dropped.
pub(crate) fn pieces(pcm: &[i16], rate: u32) -> Vec<Range<usize>> {
    if pcm.is_empty() || rate == 0 {
        return Vec::new();
    }
    let max = PIECE_SECONDS * rate as usize;
    let search = QUIET_SEARCH_SECONDS * rate as usize;
    let window = WINDOW_SECONDS * rate as usize;
    let mut pieces = Vec::new();
    let mut start = 0;
    while start < pcm.len() {
        let end = if pcm.len() - start <= max {
            pcm.len()
        } else {
            let limit = start + max;
            let low = limit - search;
            let last_window = limit - window;
            let mut best_start = low;
            let mut best_energy = window_energy(pcm, low, window);
            let mut energy = best_energy;
            for candidate in low + 1..=last_window {
                let leaving = i128::from(pcm[candidate - 1]);
                let entering = i128::from(pcm[candidate + window - 1]);
                energy -= (leaving * leaving) as u128;
                energy += (entering * entering) as u128;
                if energy < best_energy {
                    best_energy = energy;
                    best_start = candidate;
                }
            }
            best_start + window / 2
        };
        if pcm[start..end].iter().any(|&sample| sample != 0) {
            pieces.push(start..end);
        }
        start = end;
    }
    pieces
}

fn window_energy(pcm: &[i16], start: usize, len: usize) -> u128 {
    pcm[start..start + len]
        .iter()
        .map(|&sample| {
            let sample = i128::from(sample);
            (sample * sample) as u128
        })
        .sum()
}

/// Aligns each `text` char to the time of the word char it matches along a
/// longest common subsequence. Unmatched text chars take the previous matched
/// char's time, or the first word's start before the first match.
#[cfg(test)]
pub(crate) fn align(text: &str, words: &[Word]) -> Vec<CharTime> {
    align_chars(text, words).times
}

struct AlignedChars {
    times: Vec<CharTime>,
    matched: Vec<bool>,
}

fn align_chars(text: &str, words: &[Word]) -> AlignedChars {
    let text_chars: Vec<char> = text.chars().collect();
    let word_chars: Vec<(char, CharTime)> = words
        .iter()
        .flat_map(|word| word.word.chars().map(move |ch| (ch, word_time(word))))
        .collect();
    let first_start = words.first().map_or(0, |word| seconds_to_ms(word.start));
    let first = CharTime {
        start_ms: first_start,
        end_ms: first_start,
    };
    // common[row * width + column]: most chars text[row..] and words[column..] share in order
    let width = word_chars.len() + 1;
    let mut common = vec![0u16; (text_chars.len() + 1) * width];
    for row in (0..text_chars.len()).rev() {
        for column in (0..word_chars.len()).rev() {
            common[row * width + column] = if text_chars[row] == word_chars[column].0 {
                common[(row + 1) * width + column + 1].saturating_add(1)
            } else {
                common[(row + 1) * width + column].max(common[row * width + column + 1])
            };
        }
    }
    let mut times = Vec::with_capacity(text_chars.len());
    let mut matched = vec![false; text_chars.len()];
    let mut column = 0;
    let mut last = first;
    for (row, ch) in text_chars.iter().enumerate() {
        while column < word_chars.len()
            && *ch != word_chars[column].0
            && common[row * width + column + 1] > common[(row + 1) * width + column]
        {
            column += 1;
        }
        if let Some((candidate, time)) = word_chars.get(column)
            && candidate == ch
        {
            last = *time;
            matched[row] = true;
            column += 1;
        }
        times.push(last);
    }
    AlignedChars { times, matched }
}

fn word_time(word: &Word) -> CharTime {
    CharTime {
        start_ms: seconds_to_ms(word.start),
        end_ms: seconds_to_ms(word.end),
    }
}

fn is_punctuation(ch: char) -> bool {
    ch.is_ascii_punctuation()
        || matches!(
            ch,
            '。' | '、'
                | '，'
                | '．'
                | '！'
                | '？'
                | '：'
                | '；'
                | '・'
                | '…'
                | '「'
                | '」'
                | '『'
                | '』'
                | '（'
                | '）'
                | '【'
                | '】'
                | '〈'
                | '〉'
                | '《'
                | '》'
                | '—'
                | '–'
                | '〜'
        )
}

fn has_enough_coverage(text: &str, matched: &[bool]) -> bool {
    let mut significant = 0usize;
    let mut hit = 0usize;
    for (ch, matched) in text.chars().zip(matched) {
        if ch.is_whitespace() || is_punctuation(ch) {
            continue;
        }
        significant += 1;
        if *matched {
            hit += 1;
        }
    }
    significant == 0 || hit * 2 >= significant
}

fn word_cues(words: &[Word], offset_ms: u64) -> Vec<Cue> {
    let mut chars = Vec::new();
    let mut times = Vec::new();
    let mut breaks = Vec::new();
    for (index, word) in words.iter().enumerate() {
        let time = word_time(word);
        let first = word.word.chars().next();
        if !chars.is_empty()
            && first.is_some_and(|ch| ch.is_ascii_alphanumeric())
            && chars.last().is_some_and(|ch: &char| {
                ch.is_ascii_alphanumeric() || matches!(*ch, '.' | ',' | '!' | '?' | ';' | ':')
            })
        {
            chars.push(' ');
            times.push(time);
            breaks.push(false);
        }
        for ch in word.word.chars() {
            chars.push(ch);
            times.push(time);
            breaks.push(false);
        }
        if let Some(next) = words.get(index + 1)
            && seconds_to_ms(next.start) > seconds_to_ms(word.end).saturating_add(1_000)
            && let Some(last) = breaks.last_mut()
        {
            *last = true;
        }
    }
    let matched = vec![true; chars.len()];
    cues_with_breaks(&chars, &times, &matched, offset_ms, &breaks)
}

fn piece_cues(text: &str, words: &[Word], offset_ms: u64) -> Vec<Cue> {
    let aligned = align_chars(text, words);
    if !words.is_empty() && !has_enough_coverage(text, &aligned.matched) {
        word_cues(words, offset_ms)
    } else {
        cues(text, &aligned.times, &aligned.matched, offset_ms)
    }
}

fn collapse_repeats(cues: Vec<Cue>) -> Vec<Cue> {
    let mut collapsed: Vec<Cue> = Vec::with_capacity(cues.len());
    for cue in cues {
        if let Some(last) = collapsed.last_mut()
            && last.text == cue.text
            && cue.start_ms <= last.end_ms.saturating_add(1_000)
        {
            last.end_ms = last.end_ms.max(cue.end_ms);
            continue;
        }
        collapsed.push(cue);
    }
    collapsed
}

fn piece_segments(
    speaker: &str,
    text: &str,
    words: &[Word],
    offset_ms: u64,
) -> Vec<TranscriptSegment> {
    collapse_repeats(piece_cues(text, words, offset_ms))
        .into_iter()
        .map(|cue| TranscriptSegment {
            speaker: speaker.to_string(),
            start_ms: cue.start_ms,
            end_ms: cue.end_ms,
            text: cue.text,
        })
        .collect()
}

/// Splits `text` after sentence marks, keeping the mark, with ms times on the
/// room clock. A cue starts at its first matched char, or at the inherited
/// time when none matched.
pub(crate) fn cues(text: &str, times: &[CharTime], matched: &[bool], offset_ms: u64) -> Vec<Cue> {
    let chars: Vec<char> = text.chars().collect();
    let breaks = vec![false; chars.len()];
    cues_with_breaks(&chars, times, matched, offset_ms, &breaks)
}

fn cues_with_breaks(
    chars: &[char],
    times: &[CharTime],
    matched: &[bool],
    offset_ms: u64,
    breaks: &[bool],
) -> Vec<Cue> {
    let mut cues = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < chars.len() {
        let boundary = matches!(chars[index], '。' | '！' | '？' | '!' | '?')
            || (chars[index] == '.'
                && (index + 1 == chars.len() || chars[index + 1].is_whitespace()))
            || breaks[index];
        index += 1;
        if !boundary && index < chars.len() {
            continue;
        }
        let mut begin = start;
        let mut end = index;
        while begin < end && chars[begin].is_whitespace() {
            begin += 1;
        }
        while end > begin && chars[end - 1].is_whitespace() {
            end -= 1;
        }
        if begin < end {
            let first = (begin..end).find(|&i| matched[i]).unwrap_or(begin);
            cues.push(Cue {
                start_ms: offset_ms.saturating_add(times[first].start_ms),
                end_ms: offset_ms.saturating_add(times[end - 1].end_ms),
                text: chars[begin..end].iter().collect(),
            });
        }
        start = index;
    }
    cues
}

fn seconds_to_ms(seconds: f64) -> u64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        return 0;
    }
    (seconds * 1000.0).round() as u64
}

fn samples_to_ms(samples: u64, rate: u32) -> u64 {
    if rate == 0 {
        return 0;
    }
    (u128::from(samples) * 1000 / u128::from(rate)) as u64
}

pub(crate) fn wav(pcm: &[i16], sample_rate: u32) -> Vec<u8> {
    let data_bytes = u32::try_from(pcm.len().saturating_mul(2)).unwrap_or(u32::MAX);
    let mut bytes = Vec::with_capacity(44usize.saturating_add(pcm.len().saturating_mul(2)));
    bytes.extend_from_slice(&wav_header(data_bytes, sample_rate));
    for &sample in pcm {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

fn wav_header(data_bytes: u32, sample_rate: u32) -> [u8; 44] {
    let mut header = [0u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&36u32.wrapping_add(data_bytes).to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes());
    header[22..24].copy_from_slice(&1u16.to_le_bytes());
    header[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    header[28..32].copy_from_slice(&sample_rate.saturating_mul(2).to_le_bytes());
    header[32..34].copy_from_slice(&2u16.to_le_bytes());
    header[34..36].copy_from_slice(&16u16.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    header
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use http_body_util::Full;
    use hyper::{
        Response, StatusCode,
        body::{Bytes, Incoming},
    };
    use proptest::prelude::*;
    use tracing_subscriber::prelude::*;

    use super::*;

    fn time(start_ms: u64, end_ms: u64) -> CharTime {
        CharTime { start_ms, end_ms }
    }

    #[test]
    fn cuts_at_the_quietest_second_in_the_last_minute() {
        // Arrange: rate 2 (2 samples per second), 700 s of loud audio with
        // quiet seconds at 100 s (too early), 500 s, and 520 s (quietest)
        let rate = 2;
        let mut pcm = vec![10_000i16; 700 * rate as usize];
        let quiet = |pcm: &mut Vec<i16>, second: usize, level: i16| {
            let at = second * rate as usize;
            pcm[at..at + rate as usize].fill(level);
        };
        quiet(&mut pcm, 100, 0);
        quiet(&mut pcm, 500, 500);
        quiet(&mut pcm, 520, 100);

        // Act
        let ranges = pieces(&pcm, rate);

        // Assert: the limit is 540 s; the cut is at the center of the 520 s window
        let cut = 520 * rate as usize + rate as usize / 2;
        assert_eq!(ranges, [0..cut, cut..pcm.len()]);
    }

    #[test]
    fn drops_pieces_without_audio() {
        // Arrange: a silent prefix longer than 9 min, then 10 s of audio
        let rate = 1;
        let max = PIECE_SECONDS * rate as usize;
        let mut pcm = vec![0i16; max + 10];
        pcm[max..].fill(1_000);

        // Act
        let ranges = pieces(&pcm, rate);

        // Assert: the silent piece is dropped, every nonzero sample stays covered
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0], max - 60 * rate as usize..max + 10);
        assert!(pieces(&[0i16; 100], rate).is_empty());
    }

    #[test]
    fn keeps_a_short_non_silent_recording_whole() {
        // Arrange
        let pcm = vec![1i16; 16_000];

        // Act
        let ranges = pieces(&pcm, 16_000);

        // Assert
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0], 0..16_000);
    }

    #[test]
    fn splits_three_nine_minute_pieces_at_16_khz() {
        // Arrange
        let pcm = vec![1i16; 3 * PIECE_SECONDS * SAMPLE_RATE as usize];

        // Act
        let ranges = pieces(&pcm, SAMPLE_RATE);

        // Assert
        assert_eq!(ranges.first().map(|range| range.start), Some(0));
        assert_eq!(ranges.last().map(|range| range.end), Some(pcm.len()));
        assert!(ranges.windows(2).all(|pair| pair[0].end == pair[1].start));
        assert!(
            ranges
                .iter()
                .all(|range| range.end - range.start <= PIECE_SECONDS * SAMPLE_RATE as usize)
        );
    }

    fn pcm_case() -> impl Strategy<Value = (u32, Vec<i16>)> {
        (1u32..=4).prop_flat_map(|rate| {
            let max = PIECE_SECONDS * rate as usize;
            let boundary = prop_oneof![
                Just(0isize),
                Just(1),
                Just(max as isize - 1),
                Just(max as isize),
                Just(max as isize + 1),
                Just(2 * max as isize - 1),
                Just(2 * max as isize),
                Just(2 * max as isize + 1),
            ];
            let length = prop_oneof![
                (boundary, -2isize..=2).prop_map(|(base, delta)| (base + delta).max(0) as usize),
                (0usize..=3 * max + 8),
            ];
            let samples = prop::collection::vec(
                prop_oneof![Just(0i16), Just(0), Just(0), any::<i16>()],
                0..=3 * max + 8,
            );
            (length, samples).prop_map(move |(length, mut pcm)| {
                pcm.truncate(length);
                pcm.resize(length, 0);
                (rate, pcm)
            })
        })
    }

    proptest! {
        #[test]
        fn pieces_stay_within_the_limit_and_cover_every_nonzero_sample(
            (rate, pcm) in pcm_case()
        ) {
            let max = PIECE_SECONDS * rate as usize;
            let ranges = pieces(&pcm, rate);
            for pair in ranges.windows(2) {
                prop_assert!(pair[0].end <= pair[1].start);
            }
            for range in &ranges {
                prop_assert!(range.start < range.end);
                prop_assert!(range.end <= pcm.len());
                prop_assert!(range.end - range.start <= max);
                prop_assert!(pcm[range.clone()].iter().any(|&sample| sample != 0));
            }
            for (index, &sample) in pcm.iter().enumerate() {
                if sample != 0 {
                    prop_assert!(
                        ranges.iter().any(|range| range.contains(&index)),
                        "sample {index} is not covered by {ranges:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn unmatched_chars_take_the_previous_matched_time() {
        // Arrange: words drop "は" and "！", and the text starts with an extra mark
        let words = [
            Word {
                word: "今日".to_string(),
                start: 1.5,
                end: 2.0,
            },
            Word {
                word: "晴れ".to_string(),
                start: 2.5,
                end: 3.0,
            },
        ];

        // Act
        let times = align("。今日は晴れ！", &words);

        // Assert: leading "。" takes the first word's start; "は" and "！" take the previous char's time
        assert_eq!(
            times,
            [
                time(1_500, 1_500),
                time(1_500, 2_000),
                time(1_500, 2_000),
                time(1_500, 2_000),
                time(2_500, 3_000),
                time(2_500, 3_000),
                time(2_500, 3_000),
            ]
        );
    }

    #[test]
    fn skips_an_unmatched_word_char_without_shifting_later_words() {
        // Arrange: the word char X is absent from the text
        let words = [
            Word {
                word: "あい".to_string(),
                start: 0.0,
                end: 0.5,
            },
            Word {
                word: "X".to_string(),
                start: 1.0,
                end: 1.5,
            },
            Word {
                word: "うえお".to_string(),
                start: 2.0,
                end: 2.5,
            },
        ];

        // Act
        let times = align("あいうえおかきくけこ", &words);

        // Assert: "う" takes the third word's time
        assert_eq!(times[0], time(0, 500));
        assert_eq!(times[1], time(0, 500));
        assert_eq!(times[2], time(2_000, 2_500));
        assert_eq!(times[3], time(2_000, 2_500));
        assert_eq!(times[4], time(2_000, 2_500));
        assert_eq!(times[9], time(2_000, 2_500));
    }

    #[test]
    fn skips_a_word_char_that_would_cross_later_words() {
        // Arrange: "そ" comes after "うえお" in the text but before it in the words
        let words = [
            Word {
                word: "あい".to_string(),
                start: 0.0,
                end: 0.5,
            },
            Word {
                word: "そ".to_string(),
                start: 1.0,
                end: 1.5,
            },
            Word {
                word: "うえお".to_string(),
                start: 2.0,
                end: 2.5,
            },
        ];

        // Act
        let times = align("あいうえおかきくけこさしすせそ", &words);

        // Assert: "そ" is skipped and "う" keeps the third word's time
        assert_eq!(times[2], time(2_000, 2_500));
    }

    fn distinct_text_and_kept() -> impl Strategy<Value = (String, Vec<bool>)> {
        (
            prop::collection::vec(any::<u32>(), 26),
            0usize..=26,
            prop::collection::vec(any::<bool>(), 26),
        )
            .prop_map(|(keys, length, kept)| {
                let mut chars: Vec<char> = ('a'..='z').collect();
                chars.sort_by_key(|ch| keys[usize::from(*ch as u8 - b'a')]);
                chars.truncate(length);
                let text: String = chars.iter().collect();
                (text, kept.into_iter().take(length).collect())
            })
    }

    proptest! {
        #[test]
        fn kept_chars_keep_their_word_time((text, kept) in distinct_text_and_kept()) {
            let words: Vec<Word> = text
                .chars()
                .zip(&kept)
                .enumerate()
                .filter(|(_, (_, keep))| **keep)
                .map(|(index, (ch, _))| Word {
                    word: ch.to_string(),
                    start: index as f64,
                    end: index as f64 + 0.5,
                })
                .collect();
            let first_kept = kept.iter().position(|keep| *keep);
            let first_start = first_kept.map_or(0, |index| index as u64 * 1_000);

            let times = align(&text, &words);

            prop_assert_eq!(times.len(), text.chars().count());
            let mut last = time(first_start, first_start);
            for (index, keep) in kept.iter().enumerate() {
                let expected = if *keep {
                    let own = time(index as u64 * 1_000, index as u64 * 1_000 + 500);
                    last = own;
                    own
                } else {
                    last
                };
                prop_assert_eq!(times[index], expected);
            }
        }
    }

    #[test]
    fn falls_back_to_word_times_when_text_coverage_is_low() {
        // Arrange: repeated loop text far outnumbers the short word list
        let words = [
            Word {
                word: "アユーレイ。".to_string(),
                start: 11.0,
                end: 11.8,
            },
            Word {
                word: "テスト。".to_string(),
                start: 20.0,
                end: 20.5,
            },
        ];
        let text = "アユーレイ? アユーレイ? アユーレイ? アユーレイ?";

        // Act
        let segments = piece_segments("anon/room/a", text, &words, 1_000);

        // Assert: segments come from the words, with their start times
        assert_eq!(
            segments,
            [
                TranscriptSegment {
                    speaker: "anon/room/a".to_string(),
                    start_ms: 12_000,
                    end_ms: 12_800,
                    text: "アユーレイ。".to_string(),
                },
                TranscriptSegment {
                    speaker: "anon/room/a".to_string(),
                    start_ms: 21_000,
                    end_ms: 21_500,
                    text: "テスト。".to_string(),
                },
            ]
        );
    }

    #[test]
    fn collapses_repeated_identical_segments_within_a_piece() {
        // Arrange: three identical cues from an aligned text
        let words = [
            Word {
                word: "あ。".to_string(),
                start: 1.0,
                end: 2.0,
            },
            Word {
                word: "あ。".to_string(),
                start: 3.0,
                end: 4.0,
            },
            Word {
                word: "あ。".to_string(),
                start: 5.0,
                end: 6.0,
            },
        ];

        // Act
        let segments = piece_segments("anon/room/a", "あ。あ。あ。", &words, 1_000);

        // Assert: one segment spans the whole run
        assert_eq!(
            segments,
            [TranscriptSegment {
                speaker: "anon/room/a".to_string(),
                start_ms: 2_000,
                end_ms: 7_000,
                text: "あ。".to_string(),
            }]
        );
    }

    #[test]
    fn keeps_spaced_identical_segments_apart() {
        // Arrange: three identical replies more than a second apart
        let words = [
            Word {
                word: "はい。".to_string(),
                start: 10.0,
                end: 11.0,
            },
            Word {
                word: "はい。".to_string(),
                start: 95.0,
                end: 96.0,
            },
            Word {
                word: "はい。".to_string(),
                start: 300.0,
                end: 301.0,
            },
        ];

        // Act
        let segments = piece_segments("anon/room/a", "はい。はい。はい。", &words, 0);

        // Assert: each reply keeps its own time range
        assert_eq!(
            segments,
            [
                TranscriptSegment {
                    speaker: "anon/room/a".to_string(),
                    start_ms: 10_000,
                    end_ms: 11_000,
                    text: "はい。".to_string(),
                },
                TranscriptSegment {
                    speaker: "anon/room/a".to_string(),
                    start_ms: 95_000,
                    end_ms: 96_000,
                    text: "はい。".to_string(),
                },
                TranscriptSegment {
                    speaker: "anon/room/a".to_string(),
                    start_ms: 300_000,
                    end_ms: 301_000,
                    text: "はい。".to_string(),
                },
            ]
        );
    }

    #[test]
    fn a_caption_starts_at_its_first_matched_char() {
        // Arrange: the second sentence's first kanji is missing from the words
        let words = [
            Word {
                word: "はい。".to_string(),
                start: 10.0,
                end: 10.4,
            },
            Word {
                word: "に".to_string(),
                start: 95.2,
                end: 95.3,
            },
            Word {
                word: "移り".to_string(),
                start: 95.3,
                end: 95.6,
            },
            Word {
                word: "ます".to_string(),
                start: 95.6,
                end: 96.0,
            },
        ];

        // Act
        let segments = piece_segments("anon/room/a", "はい。議題に移ります。", &words, 0);

        // Assert: the second caption starts at its own first word, not the previous sentence's last
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[1].text, "議題に移ります。");
        assert_eq!(segments[1].start_ms, 95_200);
    }

    #[test]
    fn a_long_run_missing_from_the_words_keeps_later_captions_on_their_own_times() {
        // Arrange: a 13-character run is absent from the words after a matched prefix
        let words = [
            Word {
                word: "はじめの文はここにあります。".to_string(),
                start: 1.0,
                end: 2.0,
            },
            Word {
                word: "ふたつめの文もあります。".to_string(),
                start: 2.5,
                end: 3.5,
            },
            Word {
                word: "次。".to_string(),
                start: 20.0,
                end: 21.0,
            },
            Word {
                word: "終。".to_string(),
                start: 30.0,
                end: 31.0,
            },
        ];
        let text = "はじめの文はここにあります。ふたつめの文もあります。これは十四文字の欠落です。次。終。";

        // Act
        let segments = piece_segments("anon/room/a", text, &words, 0);

        // Assert: the last caption starts at its own word time
        let last = segments.last().unwrap();
        assert_eq!(last.text, "終。");
        assert_eq!(last.start_ms, 30_000);
    }

    #[test]
    fn an_unknown_word_char_does_not_skip_the_sentences_before_a_repeated_phrase() {
        // Arrange: the words contain a char absent from the text, and "テスト。" comes again later
        let words = [
            Word {
                word: "はじめの文はここにあります。".to_string(),
                start: 1.0,
                end: 2.0,
            },
            Word {
                word: "ふたつめの文もあります。".to_string(),
                start: 2.5,
                end: 3.5,
            },
            Word {
                word: "Xテスト。".to_string(),
                start: 10.0,
                end: 11.0,
            },
            Word {
                word: "ええ。".to_string(),
                start: 20.0,
                end: 21.0,
            },
            Word {
                word: "もっと。".to_string(),
                start: 25.0,
                end: 26.0,
            },
            Word {
                word: "テスト。".to_string(),
                start: 30.0,
                end: 31.0,
            },
        ];
        let text = "はじめの文はここにあります。ふたつめの文もあります。さん。よん。ご。テストを。ええ。もっと。テスト。";

        // Act
        let segments = piece_segments("anon/room/a", text, &words, 0);

        // Assert: the sentences between the two phrases keep their own times
        let starts: Vec<_> = segments
            .iter()
            .map(|segment| (segment.text.as_str(), segment.start_ms))
            .collect();
        assert!(starts.contains(&("ええ。", 20_000)), "{starts:?}");
        assert!(starts.contains(&("もっと。", 25_000)), "{starts:?}");
        assert!(starts.contains(&("テスト。", 30_000)), "{starts:?}");
    }

    #[test]
    fn splits_punctuation_free_word_cues_at_long_pauses() {
        // Arrange: two punctuation-free Japanese words with a 1.5 s gap
        let words = [
            Word {
                word: "こんにちは".to_string(),
                start: 0.0,
                end: 1.0,
            },
            Word {
                word: "さようなら".to_string(),
                start: 2.5,
                end: 3.5,
            },
        ];

        // Act
        let cues = word_cues(&words, 1_000);

        // Assert: the pause splits the fallback into two cues without spaces
        assert_eq!(
            cues,
            [
                Cue {
                    start_ms: 1_000,
                    end_ms: 2_000,
                    text: "こんにちは".to_string(),
                },
                Cue {
                    start_ms: 3_500,
                    end_ms: 4_500,
                    text: "さようなら".to_string(),
                },
            ]
        );
    }

    #[test]
    fn joins_english_word_cues_with_spaces() {
        // Arrange: two words without leading spaces
        let words = [
            Word {
                word: "Hello".to_string(),
                start: 0.0,
                end: 0.5,
            },
            Word {
                word: "world".to_string(),
                start: 0.6,
                end: 1.0,
            },
        ];

        // Act
        let cues = word_cues(&words, 0);

        // Assert: the words read as one spaced cue
        assert_eq!(
            cues,
            [Cue {
                start_ms: 0,
                end_ms: 1_000,
                text: "Hello world".to_string(),
            }]
        );
    }

    #[test]
    fn joins_english_word_cues_after_punctuation() {
        // Arrange: three words with punctuation at the joins
        let words = [
            Word {
                word: "Hello,".to_string(),
                start: 0.0,
                end: 0.5,
            },
            Word {
                word: "world.".to_string(),
                start: 0.6,
                end: 1.0,
            },
            Word {
                word: "Next".to_string(),
                start: 1.1,
                end: 1.5,
            },
        ];

        // Act
        let cues = word_cues(&words, 0);

        // Assert: the words read as two spaced cues split after the sentence period
        assert_eq!(
            cues,
            [
                Cue {
                    start_ms: 0,
                    end_ms: 1_000,
                    text: "Hello, world.".to_string(),
                },
                Cue {
                    start_ms: 1_100,
                    end_ms: 1_500,
                    text: "Next".to_string(),
                },
            ]
        );
    }

    fn dropped_text_and_words() -> impl Strategy<Value = (String, Vec<Word>, u64)> {
        let ch = prop_oneof![
            6 => Just('あ'),
            2 => Just('い'),
            2 => Just('う'),
            4 => Just('。'),
            2 => Just('！'),
            2 => Just('？'),
            1 => Just('!'),
            1 => Just('?'),
            1 => Just('.'),
            1 => Just(' '),
            1 => Just('ー'),
            1 => Just('a'),
            1 => Just('b'),
        ];
        let pieces = prop::collection::vec(prop::collection::vec(ch, 1..=4), 0..=8);
        let drop_rate = prop_oneof![0.0f64..=0.45, 0.55f64..=1.0];
        (pieces, drop_rate, 0u64..=5_000)
            .prop_flat_map(|(pieces, rate, offset)| {
                let significant = pieces
                    .iter()
                    .flatten()
                    .filter(|ch| !ch.is_whitespace() && !is_punctuation(**ch))
                    .count();
                (
                    prop::collection::vec(0.0f64..1.0, significant),
                    Just(pieces),
                    Just(rate),
                    Just(offset),
                )
            })
            .prop_map(|(draws, pieces, rate, offset)| {
                let mut drops = draws.into_iter().map(|draw| draw < rate);
                let mut text = String::new();
                let mut words = Vec::new();
                for (index, chars) in pieces.into_iter().enumerate() {
                    let mut word = String::new();
                    for ch in chars {
                        text.push(ch);
                        if !ch.is_whitespace()
                            && !is_punctuation(ch)
                            && drops.next().unwrap_or(false)
                        {
                            continue;
                        }
                        word.push(ch);
                    }
                    if word.is_empty() {
                        continue;
                    }
                    let start = index as f64 * 0.5;
                    words.push(Word {
                        word,
                        start,
                        end: start + 0.4,
                    });
                }
                (text, words, offset)
            })
    }

    proptest! {
        #[test]
        fn cues_follow_the_dropped_character_coverage((text, words, offset) in dropped_text_and_words()) {
            let significant = text
                .chars()
                .filter(|ch| !ch.is_whitespace() && !is_punctuation(*ch))
                .count();
            let kept = words
                .iter()
                .flat_map(|word| word.word.chars())
                .filter(|ch| !ch.is_whitespace() && !is_punctuation(*ch))
                .count();
            prop_assume!(significant > 0);
            let dropped = significant - kept;
            let actual = piece_cues(&text, &words, offset);
            if dropped * 2 <= significant {
                let aligned = align_chars(&text, &words);
                let expected = cues(&text, &aligned.times, &aligned.matched, offset);
                prop_assert_eq!(actual, expected);
            } else {
                prop_assume!(!words.is_empty());
                let expected = word_cues(&words, offset);
                prop_assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn splits_cues_after_sentence_marks_on_the_room_clock() {
        // Arrange: three cues, the last without a mark, and a trailing blank cue
        let text = "あ。い！う? ";
        let times: Vec<CharTime> = (0..text.chars().count() as u64)
            .map(|index| time(index * 100, index * 100 + 50))
            .collect();

        // Act
        let matched = vec![true; times.len()];
        let split = cues(text, &times, &matched, 1_000);

        // Assert
        assert_eq!(
            split,
            [
                Cue {
                    start_ms: 1_000,
                    end_ms: 1_150,
                    text: "あ。".to_string(),
                },
                Cue {
                    start_ms: 1_200,
                    end_ms: 1_350,
                    text: "い！".to_string(),
                },
                Cue {
                    start_ms: 1_400,
                    end_ms: 1_550,
                    text: "う?".to_string(),
                },
            ]
        );
        assert!(cues("", &[], &[], 0).is_empty());
        assert!(cues("   ", &[time(0, 0), time(0, 0), time(0, 0)], &[true; 3], 0).is_empty());
    }

    #[test]
    fn splits_english_cues_after_sentence_periods_only() {
        // Arrange: a decimal and a period with no following space are not sentence ends
        let text = "Hello everyone. Today we cover 3.5 items. Thanks.";
        let times: Vec<CharTime> = (0..text.chars().count() as u64)
            .map(|index| time(index * 100, index * 100 + 50))
            .collect();

        // Act
        let matched = vec![true; times.len()];
        let split = cues(text, &times, &matched, 0);

        // Assert: three cues and no split inside 3.5 or after a period with no following space
        assert_eq!(
            split
                .iter()
                .map(|cue| cue.text.as_str())
                .collect::<Vec<_>>(),
            ["Hello everyone.", "Today we cover 3.5 items.", "Thanks.",]
        );
        let dotted = "e.g.x";
        let dotted_times: Vec<CharTime> = (0..dotted.chars().count() as u64)
            .map(|index| time(index * 100, index * 100 + 50))
            .collect();
        let dotted_matched = vec![true; dotted_times.len()];
        assert_eq!(
            cues(dotted, &dotted_times, &dotted_matched, 0)
                .iter()
                .map(|cue| cue.text.as_str())
                .collect::<Vec<_>>(),
            ["e.g.x"]
        );
    }

    struct ScriptedResponse {
        status: StatusCode,
        body: String,
        retry_after: Option<u64>,
    }

    struct AsrStub {
        url: String,
        arrivals: tokio::sync::mpsc::UnboundedReceiver<tokio::time::Instant>,
        _server: http_server::HttpServer,
    }

    async fn scripted_asr(responses: Vec<ScriptedResponse>) -> AsrStub {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let responses = Arc::new(Mutex::new(VecDeque::from(responses)));
        let (sender, arrivals) = tokio::sync::mpsc::unbounded_channel();
        let server = http_server::HttpServer::run(
            listener,
            move |_request: hyper::Request<Incoming>, _peer: std::net::SocketAddr| {
                let responses = Arc::clone(&responses);
                let sender = sender.clone();
                async move {
                    sender.send(tokio::time::Instant::now()).ok();
                    let scripted =
                        responses
                            .lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or(ScriptedResponse {
                                status: StatusCode::INTERNAL_SERVER_ERROR,
                                body: "no scripted response".to_string(),
                                retry_after: None,
                            });
                    let mut builder = Response::builder().status(scripted.status);
                    if let Some(seconds) = scripted.retry_after {
                        builder = builder.header("retry-after", seconds.to_string());
                    }
                    builder.body(Full::new(Bytes::from(scripted.body))).unwrap()
                }
            },
        );
        AsrStub {
            url,
            arrivals,
            _server: server,
        }
    }

    fn ok_response() -> ScriptedResponse {
        ScriptedResponse {
            status: StatusCode::OK,
            body: r#"{"text":"ok","words":[]}"#.to_string(),
            retry_after: None,
        }
    }

    async fn read_request(stream: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt;

        let mut data = Vec::new();
        let mut buffer = [0u8; 4096];
        let header_end = loop {
            let read = stream.read(&mut buffer).await.unwrap();
            if read == 0 {
                return;
            }
            data.extend_from_slice(&buffer[..read]);
            if let Some(position) = data.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let headers = String::from_utf8_lossy(&data[..header_end]).to_ascii_lowercase();
        let content_length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        while data.len() < header_end + content_length {
            let read = stream.read(&mut buffer).await.unwrap();
            if read == 0 {
                break;
            }
            data.extend_from_slice(&buffer[..read]);
        }
    }

    async fn write_http_response(stream: &mut tokio::net::TcpStream, status: &str, body: &str) {
        use tokio::io::AsyncWriteExt;

        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
    }

    struct RetryLog(tokio::sync::mpsc::UnboundedSender<()>);

    impl<S> tracing_subscriber::Layer<S> for RetryLog
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _context: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() != tracing::Level::WARN {
                return;
            }
            let mut message = String::new();
            struct Message<'a>(&'a mut String);
            impl tracing::field::Visit for Message<'_> {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if field.name() == "message" {
                        *self.0 = format!("{value:?}");
                    }
                }

                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    if field.name() == "message" {
                        *self.0 = value.to_string();
                    }
                }
            }
            event.record(&mut Message(&mut message));
            if message.contains("retrying the ASR request") {
                let _ = self.0.send(());
            }
        }
    }

    fn retry_harness() -> (
        std::sync::mpsc::Sender<()>,
        tokio::sync::mpsc::UnboundedReceiver<()>,
        tracing::subscriber::DefaultGuard,
    ) {
        let (gate_sender, gate_receiver) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let _ = gate_receiver.recv();
        });
        let (warn_sender, warns) = tokio::sync::mpsc::unbounded_channel();
        let guard = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(RetryLog(warn_sender)),
        );
        (gate_sender, warns, guard)
    }

    async fn wait_for_arrival(
        task: &mut tokio::task::JoinHandle<Result<AsrResponse>>,
        arrivals: &mut tokio::sync::mpsc::UnboundedReceiver<tokio::time::Instant>,
    ) -> tokio::time::Instant {
        tokio::select! {
            instant = arrivals.recv() => instant.expect("the ASR stub stays alive"),
            result = &mut *task => match result {
                Ok(Ok(_)) => panic!("transcription finished before the next request"),
                Ok(Err(error)) => panic!("transcription failed before the next request: {error:#}"),
                Err(error) => panic!("transcription task failed: {error}"),
            },
        }
    }

    async fn wait_for_retry(
        task: &mut tokio::task::JoinHandle<Result<AsrResponse>>,
        warns: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
    ) {
        tokio::select! {
            warn = warns.recv() => assert!(warn.is_some(), "retry warning channel closed"),
            result = &mut *task => match result {
                Ok(Ok(_)) => panic!("transcription finished before retrying"),
                Ok(Err(error)) => panic!("transcription failed before retrying: {error:#}"),
                Err(error) => panic!("transcription task failed: {error}"),
            },
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retries_429_and_503_with_exponential_backoff() {
        // Arrange: the service answers 429, then 503, then 200
        let (_gate_sender, mut warns, _guard) = retry_harness();
        let mut stub = scripted_asr(vec![
            ScriptedResponse {
                status: StatusCode::TOO_MANY_REQUESTS,
                body: "busy".to_string(),
                retry_after: None,
            },
            ScriptedResponse {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: "cold".to_string(),
                retry_after: None,
            },
            ok_response(),
        ])
        .await;
        let client = AsrClient::new(&stub.url, "cohere-transcribe-2", "ja", false);
        let pcm = [1i16, 2, 3];

        // Act
        let mut task = tokio::spawn(async move { client.transcribe(&pcm).await });
        let first = wait_for_arrival(&mut task, &mut stub.arrivals).await;
        wait_for_retry(&mut task, &mut warns).await;
        tokio::time::advance(Duration::from_secs(2)).await;
        let second = wait_for_arrival(&mut task, &mut stub.arrivals).await;
        wait_for_retry(&mut task, &mut warns).await;
        tokio::time::advance(Duration::from_secs(4)).await;
        let third = wait_for_arrival(&mut task, &mut stub.arrivals).await;
        let response = task.await.unwrap().unwrap();

        // Assert: the delays double from 2 s to 4 s
        assert_eq!(second - first, Duration::from_secs(2));
        assert_eq!(third - second, Duration::from_secs(4));
        assert_eq!(response.text, "ok");
    }

    #[tokio::test(start_paused = true)]
    async fn honours_retry_after_up_to_the_cap() {
        // Arrange: the service asks for 7 s and then 120 s
        let (_gate_sender, mut warns, _guard) = retry_harness();
        let mut stub = scripted_asr(vec![
            ScriptedResponse {
                status: StatusCode::TOO_MANY_REQUESTS,
                body: "busy".to_string(),
                retry_after: Some(7),
            },
            ScriptedResponse {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: "cold".to_string(),
                retry_after: Some(120),
            },
            ok_response(),
        ])
        .await;
        let client = AsrClient::new(&stub.url, "cohere-transcribe-2", "ja", false);

        // Act
        let mut task = tokio::spawn(async move { client.transcribe(&[1i16]).await });
        let first = wait_for_arrival(&mut task, &mut stub.arrivals).await;
        wait_for_retry(&mut task, &mut warns).await;
        tokio::time::advance(Duration::from_secs(7)).await;
        let second = wait_for_arrival(&mut task, &mut stub.arrivals).await;
        wait_for_retry(&mut task, &mut warns).await;
        tokio::time::advance(Duration::from_secs(60)).await;
        let third = wait_for_arrival(&mut task, &mut stub.arrivals).await;
        task.await.unwrap().unwrap();

        // Assert: Retry-After is honoured and capped at 60 s
        assert_eq!(second - first, Duration::from_secs(7));
        assert_eq!(third - second, Duration::from_secs(60));
    }

    #[tokio::test(start_paused = true)]
    async fn retries_a_dropped_connection() {
        // Arrange: the first connection closes without an answer, the second succeeds
        let (_gate_sender, mut warns, _guard) = retry_harness();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let requests_server = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                read_request(&mut stream).await;
                let count = requests_server.fetch_add(1, Ordering::Relaxed) + 1;
                if count == 1 {
                    drop(stream);
                } else {
                    write_http_response(&mut stream, "200 OK", r#"{"text":"ok","words":[]}"#).await;
                }
            }
        });
        let client = AsrClient::new(&url, "cohere-transcribe-2", "ja", false);
        let pcm = [1i16, 2, 3];

        // Act
        let mut task = tokio::spawn(async move { client.transcribe(&pcm).await });
        wait_for_retry(&mut task, &mut warns).await;
        tokio::time::advance(Duration::from_secs(2)).await;
        let response = task.await.unwrap().unwrap();

        // Assert: one retry followed the dropped connection
        assert_eq!(response.text, "ok");
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn retries_a_body_cut_off_mid_answer() {
        // Arrange: the first answer stops before its content-length, the second is whole
        let (_gate_sender, mut warns, _guard) = retry_harness();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let requests_server = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;

            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                read_request(&mut stream).await;
                let count = requests_server.fetch_add(1, Ordering::Relaxed) + 1;
                if count == 1 {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\nconnection: close\r\n\r\n{\"text\":",
                        )
                        .await
                        .unwrap();
                    stream.shutdown().await.unwrap();
                } else {
                    write_http_response(&mut stream, "200 OK", r#"{"text":"ok","words":[]}"#).await;
                }
            }
        });
        let client = AsrClient::new(&url, "cohere-transcribe-2", "ja", false);
        let pcm = [1i16, 2, 3];

        // Act
        let mut task = tokio::spawn(async move { client.transcribe(&pcm).await });
        wait_for_retry(&mut task, &mut warns).await;
        tokio::time::advance(Duration::from_secs(2)).await;
        let response = task.await.unwrap().unwrap();

        // Assert: the cut-off body was retried
        assert_eq!(response.text, "ok");
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn retries_a_503_that_arrives_after_six_minutes() {
        // Arrange: the first request answers 503 after six minutes, then the next succeeds
        let (_gate_sender, mut warns, _guard) = retry_harness();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (arrival_sender, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
        let (release_sender, release_receiver) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request(&mut stream).await;
            arrival_sender.send(tokio::time::Instant::now()).ok();
            release_receiver.await.unwrap();
            write_http_response(&mut stream, "503 Service Unavailable", "cold").await;
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request(&mut stream).await;
            arrival_sender.send(tokio::time::Instant::now()).ok();
            write_http_response(&mut stream, "200 OK", r#"{"text":"ok","words":[]}"#).await;
        });
        let client = AsrClient::new(&url, "cohere-transcribe-2", "ja", false);

        // Act
        let mut task = tokio::spawn(async move { client.transcribe(&[1i16]).await });
        let first = arrivals.recv().await.unwrap();
        tokio::time::advance(Duration::from_secs(6 * 60)).await;
        release_sender.send(()).unwrap();
        wait_for_retry(&mut task, &mut warns).await;
        tokio::time::advance(Duration::from_secs(2)).await;
        let second = arrivals.recv().await.unwrap();
        let response = task.await.unwrap().unwrap();

        // Assert: the budget starts at the first failure, not before the request
        assert_eq!(response.text, "ok");
        assert_eq!(second - first, Duration::from_secs(6 * 60 + 2));
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_retry_a_400_response() {
        // Arrange
        let (_gate_sender, _warns, _guard) = retry_harness();
        let mut stub = scripted_asr(vec![ScriptedResponse {
            status: StatusCode::BAD_REQUEST,
            body: "bad request".to_string(),
            retry_after: None,
        }])
        .await;
        let client = AsrClient::new(&stub.url, "cohere-transcribe-2", "ja", false);

        // Act
        let Err(error) = client.transcribe(&[1i16]).await else {
            panic!("a 400 response should fail");
        };

        // Assert: one request, with the status and body in the error
        let mut arrivals = 0;
        while stub.arrivals.try_recv().is_ok() {
            arrivals += 1;
        }
        let error = format!("{error:#}");
        assert_eq!(arrivals, 1);
        assert!(error.contains("400 Bad Request"), "{error}");
        assert!(error.contains("bad request"), "{error}");
    }

    #[test]
    fn writes_a_16_bit_mono_wav() {
        // Arrange
        let pcm = [0x0102i16, -1i16];

        // Act
        let bytes = wav(&pcm, 16_000);

        // Assert: the 44-byte header, then little-endian samples
        assert_eq!(bytes.len(), 44 + 4);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 40);
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(bytes[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(bytes[22..24].try_into().unwrap()), 1);
        assert_eq!(
            u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            16_000
        );
        assert_eq!(
            u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
            32_000
        );
        assert_eq!(u16::from_le_bytes(bytes[32..34].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(bytes[34..36].try_into().unwrap()), 16);
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 4);
        assert_eq!(&bytes[44..46], &0x0102i16.to_le_bytes());
        assert_eq!(&bytes[46..48], &(-1i16).to_le_bytes());
    }
}
