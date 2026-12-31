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

/// Message, level, span, fields, and the fields of the outermost span.
type LoggedEvent = (String, Level, Option<&'static str>, Fields, Fields);

#[derive(Clone, Default)]
pub(crate) struct EventSpans(Arc<Mutex<Vec<LoggedEvent>>>);

impl EventSpans {
    pub(crate) fn spans_of(&self, message: &str) -> Vec<Option<&'static str>> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(logged, ..)| logged == message)
            .map(|(_, _, span, ..)| *span)
            .collect()
    }

    pub(crate) fn warnings(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, level, ..)| *level == Level::WARN)
            .map(|(message, ..)| message.clone())
            .collect()
    }

    /// The fields of each event with `message`, and of its outermost span.
    pub(crate) fn fields_of(&self, message: &str) -> Vec<(Fields, Fields)> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(logged, ..)| logged == message)
            .map(|(.., fields, root)| (fields.clone(), root.clone()))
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
        let root_fields = ctx
            .event_scope(event)
            .and_then(|scope| scope.from_root().next())
            .and_then(|span| span.extensions().get::<Fields>().cloned())
            .unwrap_or_default();
        let span = ctx.event_span(event).map(|span| span.name());
        let message = fields.remove("message").unwrap_or_default();
        let level = *event.metadata().level();
        self.0
            .lock()
            .unwrap()
            .push((message, level, span, fields, root_fields));
    }
}
