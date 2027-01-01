use std::{sync::Arc, time::Duration};

use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;

use crate::{
    echo_translation,
    gemini::{self, AgentPlatform},
    target_language::TargetLanguage,
};

/// How far a translation trails its source audio.
pub(crate) const GEMINI_DELAY: Duration = Duration::from_millis(3_700);
/// Time from the start of a sentence to the first piece of its source transcript.
pub(crate) const TRANSCRIPTION_DELAY: Duration = Duration::from_millis(1_300);

pub(crate) enum TranslationOutput {
    ConnectionStarted,
    Audio(Vec<i16>),
    SourceTranscript(Transcript),
    TranslatedTranscript(Transcript),
}

/// A piece of an utterance's text; `finished` marks the last piece.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Transcript {
    pub(crate) text: String,
    pub(crate) finished: bool,
}

#[derive(Clone)]
pub(crate) enum TranslationEngine {
    Gemini { platform: Arc<AgentPlatform> },
    Echo,
}

impl TranslationEngine {
    pub(crate) fn start(
        &self,
        language: &'static TargetLanguage,
        pcm_receiver: mpsc::Receiver<Vec<i16>>,
        translated_sender: mpsc::Sender<TranslationOutput>,
    ) -> AbortOnDropHandle<()> {
        AbortOnDropHandle::new(match self {
            Self::Gemini { platform } => tokio::spawn(gemini::translate(
                platform.clone(),
                language.code,
                pcm_receiver,
                translated_sender,
            )),
            Self::Echo => tokio::spawn(echo_translation::translate(
                GEMINI_DELAY,
                pcm_receiver,
                translated_sender,
            )),
        })
    }
}
