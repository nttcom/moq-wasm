pub(crate) const TEXT_TRACK_PREFIX: &str = "text_";
pub(crate) const SOURCE_TEXT_TRACK: &str = "text_ja";
const TRANSLATED_TRACK_PREFIX: &str = "audio_";

#[derive(PartialEq, Eq, Hash)]
pub(crate) struct TargetLanguage {
    pub(crate) code: &'static str,
}

pub(crate) const TARGET_LANGUAGES: [TargetLanguage; 5] = [
    TargetLanguage { code: "en" },
    TargetLanguage { code: "es" },
    TargetLanguage { code: "de" },
    TargetLanguage { code: "ko" },
    TargetLanguage { code: "zh-Hans" },
];

impl TargetLanguage {
    pub(crate) fn track_name(&self) -> String {
        format!("{TRANSLATED_TRACK_PREFIX}{}", self.code)
    }

    pub(crate) fn text_track_name(&self) -> String {
        format!("{TEXT_TRACK_PREFIX}{}", self.code)
    }
}

pub(crate) fn find_by_code(code: &str) -> Option<&'static TargetLanguage> {
    TARGET_LANGUAGES
        .iter()
        .find(|language| language.code == code)
}
