use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use tracing::{
    Event, Level, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

pub(crate) type Fields = BTreeMap<&'static str, String>;

#[derive(Clone)]
pub(crate) struct LoggedEvent {
    message: String,
    level: Level,
    span: Option<&'static str>,
    pub(crate) fields: Fields,
    pub(crate) root_span_fields: Fields,
}

#[derive(Clone, Default)]
pub(crate) struct EventSpans(Arc<Mutex<Vec<LoggedEvent>>>);

impl EventSpans {
    pub(crate) fn spans_of(&self, message: &str) -> Vec<Option<&'static str>> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|logged| logged.message == message)
            .map(|logged| logged.span)
            .collect()
    }

    pub(crate) fn warnings(&self) -> Vec<String> {
        self.messages_at(Level::WARN)
    }

    pub(crate) fn errors(&self) -> Vec<String> {
        self.messages_at(Level::ERROR)
    }

    fn messages_at(&self, wanted: Level) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|logged| logged.level == wanted)
            .map(|logged| logged.message.clone())
            .collect()
    }

    pub(crate) fn events_of(&self, message: &str) -> Vec<LoggedEvent> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|logged| logged.message == message)
            .cloned()
            .collect()
    }
}

struct FieldVisitor<'a>(&'a mut Fields);

impl Visit for FieldVisitor<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name(), format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name(), value.to_string());
    }
}

impl<S> Layer<S> for EventSpans
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attributes: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut fields = Fields::new();
        attributes.record(&mut FieldVisitor(&mut fields));
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(fields);
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id)
            && let Some(fields) = span.extensions_mut().get_mut::<Fields>()
        {
            values.record(&mut FieldVisitor(fields));
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut fields = Fields::new();
        event.record(&mut FieldVisitor(&mut fields));
        let root_span_fields = ctx
            .event_scope(event)
            .and_then(|scope| scope.from_root().next())
            .and_then(|span| span.extensions().get::<Fields>().cloned())
            .unwrap_or_default();
        let span = ctx.event_span(event).map(|span| span.name());
        let message = fields.remove("message").unwrap_or_default();
        self.0.lock().unwrap().push(LoggedEvent {
            message,
            level: *event.metadata().level(),
            span,
            fields,
            root_span_fields,
        });
    }
}
