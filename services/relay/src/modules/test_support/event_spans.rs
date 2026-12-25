use std::sync::{Arc, Mutex};

use tracing::{
    Event, Level, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

type LoggedEvent = (String, Level, Option<&'static str>);

#[derive(Clone, Default)]
pub(crate) struct EventSpans(Arc<Mutex<Vec<LoggedEvent>>>);

impl EventSpans {
    pub(crate) fn spans_of(&self, message: &str) -> Vec<Option<&'static str>> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(logged, ..)| logged == message)
            .map(|(.., span)| *span)
            .collect()
    }

    pub(crate) fn warnings(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, level, _)| *level == Level::WARN)
            .map(|(message, ..)| message.clone())
            .collect()
    }
}

struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S> Layer<S> for EventSpans
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut message = Message(String::new());
        event.record(&mut message);
        let span = ctx.event_span(event).map(|span| span.name());
        self.0
            .lock()
            .unwrap()
            .push((message.0, *event.metadata().level(), span));
    }
}
