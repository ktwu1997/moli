//! Keeps a task's scheduling state alongside resource attribution across V8 jobs.

use moli_webidl::WebIdlEnumSnapshot;

use super::{PrioritySource, SchedulerId, SchedulingState, TaskPriority, task_signal};
use crate::util::v8_string;

const SCHEDULING_TAG: &str = "\0moli-scheduling\0";

struct ContinuationData<'s> {
    scheduler: SchedulerId,
    priority: Option<TaskPriority>,
    signal: Option<v8::Local<'s, v8::Object>>,
    resource: String,
}

impl<'s> ContinuationData<'s> {
    fn read(scope: &mut v8::PinScope<'s, '_>, value: v8::Local<'s, v8::Value>) -> Option<Self> {
        let (text, signal) = if let Ok(array) = v8::Local::<v8::Array>::try_from(value) {
            (
                array.get_index(scope, 0)?,
                Some(v8::Local::<v8::Object>::try_from(array.get_index(scope, 1)?).ok()?),
            )
        } else {
            (value, None)
        };
        let text = v8::Local::<v8::String>::try_from(text).ok()?;
        let mut prefix = [0; SCHEDULING_TAG.len()];
        if text.length() < prefix.len() {
            return None;
        }
        text.write_v2(scope, 0, &mut prefix, v8::WriteFlags::empty());
        if !SCHEDULING_TAG.encode_utf16().eq(prefix) {
            return None;
        }
        let text = text.to_rust_string_lossy(scope);
        let mut fields = text.strip_prefix(SCHEDULING_TAG)?.splitn(3, '\0');
        let scheduler = SchedulerId(fields.next()?.parse().ok()?);
        let priority = match fields.next()? {
            "background" => Some(TaskPriority::Background),
            "user-visible" => Some(TaskPriority::UserVisible),
            "user-blocking" => Some(TaskPriority::UserBlocking),
            "signal" if signal.is_some() => None,
            _ => return None,
        };
        Some(Self {
            scheduler,
            priority,
            signal,
            resource: fields.next()?.to_owned(),
        })
    }
}

fn pack<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    scheduler: SchedulerId,
    priority: Option<TaskPriority>,
    signal: Option<v8::Local<'s, v8::Object>>,
    resource: v8::Local<'s, v8::Value>,
) -> v8::Local<'s, v8::Value> {
    let priority = priority.map_or("signal", |priority| priority.snapshot_token());
    let header = v8_string(
        scope,
        &format!("{SCHEDULING_TAG}{}\0{priority}\0", scheduler.0),
    )
    .expect("scheduling metadata fits in a V8 string");
    let text = match v8::Local::<v8::String>::try_from(resource) {
        Ok(resource) => v8::String::concat(scope, header, resource)
            .expect("continuation data fits in a V8 string"),
        Err(_) => header,
    };
    let Some(signal) = signal else {
        return text.into();
    };

    // A continuation inherits its signal as a traced JS edge. Allocate the
    // carrier in the signal's realm so it retains only the realm of that
    // explicitly inherited object. Fixed, unabortable state stays primitive.
    let context = signal
        .get_creation_context(scope)
        .expect("a native AbortSignal has a creation context");
    let scope = &mut v8::ContextScope::new(scope, context);
    v8::Array::new_with_elements(scope, &[text.into(), signal.into()]).into()
}

pub(in crate::scheduling) fn with_scheduling_state<'s, R>(
    scope: &mut v8::PinScope<'s, '_>,
    state: SchedulingState,
    signal: Option<v8::Local<'s, v8::Object>>,
    invoke: impl FnOnce(&mut v8::PinScope<'s, '_>) -> R,
) -> R {
    let previous = scope.get_continuation_preserved_embedder_data();
    let resource = resource_data(scope);
    let priority = match state.priority {
        PrioritySource::Fixed(priority) => Some(priority),
        PrioritySource::Signal(_) => None,
    };
    let data = pack(scope, state.scheduler, priority, signal, resource);
    scope.set_continuation_preserved_embedder_data(data);
    let result = invoke(scope);
    scope.set_continuation_preserved_embedder_data(previous);
    result
}

pub(in crate::scheduling) fn scheduling_state<'s>(
    scope: &mut v8::PinScope<'s, '_>,
) -> Option<(SchedulingState, Option<v8::Local<'s, v8::Object>>)> {
    let value = scope.get_continuation_preserved_embedder_data();
    let data = ContinuationData::read(scope, value)?;
    let priority = match data.priority {
        Some(priority) => PrioritySource::Fixed(priority),
        None => PrioritySource::Signal(task_signal::priority_cell(scope, data.signal?)?),
    };
    Some((
        SchedulingState {
            scheduler: data.scheduler,
            priority,
        },
        data.signal,
    ))
}

pub(crate) fn resource_data<'s>(scope: &mut v8::PinScope<'s, '_>) -> v8::Local<'s, v8::Value> {
    let value = scope.get_continuation_preserved_embedder_data();
    let Some(data) = ContinuationData::read(scope, value) else {
        return value;
    };
    if data.resource.is_empty() {
        v8::undefined(scope).into()
    } else {
        v8_string(scope, &data.resource)
            .expect("the original continuation resource data fits in a V8 string")
            .into()
    }
}

pub(crate) fn with_resource_data<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    resource: v8::Local<'s, v8::Value>,
) -> v8::Local<'s, v8::Value> {
    let value = scope.get_continuation_preserved_embedder_data();
    let Some(data) = ContinuationData::read(scope, value) else {
        return resource;
    };
    pack(scope, data.scheduler, data.priority, data.signal, resource)
}
