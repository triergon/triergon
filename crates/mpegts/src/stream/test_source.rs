use super::entity::TraceOrigin;
use super::{MediaEntityEnd, TraceEvent, TransportStream};
use crate::compat::pes::SourceContext;
use crate::{PacketFormat, ParseLimits};
use std::sync::atomic::AtomicBool;
use triergon_core::{
    Budget, Bytes, InputCursor, InputWindow, SourceCapabilities, SourceId, Step, WorkBudget,
};

#[expect(
    clippy::large_enum_variant,
    reason = "test recorder retains the original inline owned source event; no extra boxed allocation"
)]
pub(crate) enum Item {
    Event(TraceEvent, SourceContext, TraceOrigin),
    End(MediaEntityEnd),
}
pub(crate) struct Run {
    pub(crate) items: Vec<Item>,
    pub(crate) input: InputCursor,
}
pub(crate) fn new_source(
    budget: &Budget,
    format: PacketFormat,
    length: Option<u64>,
) -> (TransportStream, InputCursor) {
    let input = InputCursor::new(
        budget,
        SourceId(1),
        SourceCapabilities {
            length,
            random_access: false,
        },
        4096,
    )
    .unwrap();
    let stream = TransportStream::new(budget.clone(), format, ParseLimits::default(), 1).unwrap();
    (stream, input)
}
pub(crate) fn record(
    data: &[u8],
    budget: &Budget,
    format: PacketFormat,
    length: Option<u64>,
) -> Run {
    let (mut stream, mut input) = new_source(budget, format, length);
    let cancel = AtomicBool::new(false);
    let mut ordinal = 0;
    let mut items = Vec::new();
    for _ in 0..500_000 {
        match stream
            .poll_observed(&mut input, &mut WorkBudget::new(17), &cancel)
            .unwrap()
        {
            Step::Ready(event) => {
                let finished = matches!(event.event(), TraceEvent::Finished);
                let context = SourceContext {
                    source_event_ordinal: ordinal,
                    epochs: stream.source_epochs(),
                    byte_run_epoch: None,
                };
                ordinal += 1;
                items.push(Item::Event(event.event, context, event.origin));
                if finished {
                    return Run { items, input };
                }
            }
            Step::Yield => {}
            Step::NeedInput(r) => {
                let at = usize::try_from(r.offset).unwrap();
                if at == data.len() {
                    input.finish(r.source, r.token).unwrap();
                } else {
                    let end = data.len().min(at + r.maximum.min(7));
                    input
                        .provide(
                            &InputWindow::new(
                                r.source,
                                r.token,
                                r.offset,
                                Bytes::copy_from_slice(budget, &data[at..end]).unwrap(),
                            )
                            .unwrap(),
                        )
                        .unwrap();
                }
            }
            Step::End(_) => {
                let end = stream
                    .media_entity_end(&mut input, &mut WorkBudget::new(1), &cancel)
                    .unwrap()
                    .unwrap();
                items.push(Item::End(end));
                stream.end_of_source().unwrap();
            }
        }
    }
    panic!("bounded source guard did not finish")
}
