//! Input held back while the attachment's bounded queue is full.
use bmux_cli::attach::{
    NativeAttachEvent, NativeAttachHandle, NativeOfferError, NativePanePointer,
};
use std::time::Duration;

/// How soon events held back for a full attachment queue are offered again.
pub(super) const INPUT_BACKLOG_RETRY: Duration = Duration::from_millis(2);

/// Most events held back for a full attachment queue. Pointer motion and scrolling coalesce,
/// so this fills only with keys and clicks typed faster than the attachment drains them.
pub(super) const MAX_INPUT_BACKLOG: usize = 1024;

/// Events for the attachment held back while its bounded queue is full. A full queue is
/// backpressure, never a reason to close the window: events wait here in order and are offered
/// again on the next wake. Pointer motion coalesces (the latest position wins) and scrolling
/// sums, so a stalled attachment does not grow the backlog with them. Once the attachment ended there
/// is nobody to take them: they are dropped, and how it ended reaches the window by itself.
#[derive(Default)]
pub(super) struct InputBacklog(pub(super) std::collections::VecDeque<NativeAttachEvent>);

impl InputBacklog {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Offer `event` after everything held back, holding it too if the queue is full.
    pub(super) fn deliver(&mut self, handle: &NativeAttachHandle, event: NativeAttachEvent) {
        self.deliver_traced(handle, event, None);
    }

    /// [`Self::deliver`] with a key's latency trace, which rides with the event when it is
    /// offered at once (a held event's trace is dropped: its latency is the backlog's).
    pub(super) fn deliver_traced(
        &mut self,
        handle: &NativeAttachHandle,
        event: NativeAttachEvent,
        trace: Option<bmux_plugin_sdk::perf_telemetry::trace::KeyTrace>,
    ) {
        self.flush(handle);
        if !self.0.is_empty() {
            self.hold(event);
            return;
        }
        match handle.offer_traced(event, trace) {
            Err(NativeOfferError::Full(event)) => self.hold(*event),
            Ok(()) | Err(NativeOfferError::Closed(_)) => {}
        }
    }

    /// Offer held events in order until the queue is full again.
    pub(super) fn flush(&mut self, handle: &NativeAttachHandle) {
        while let Some(event) = self.0.pop_front() {
            match handle.offer(event) {
                Ok(()) => {}
                Err(NativeOfferError::Full(event)) => {
                    self.0.push_front(*event);
                    break;
                }
                Err(NativeOfferError::Closed(_)) => self.0.clear(),
            }
        }
    }

    fn hold(&mut self, event: NativeAttachEvent) {
        if let Some(last) = self.0.back_mut()
            && coalesce_pointer(last, &event)
        {
            return;
        }
        if self.0.len() >= MAX_INPUT_BACKLOG {
            if let Some(motion) = self.0.iter().position(is_pointer_motion) {
                self.0.remove(motion);
            } else if is_pointer_motion(&event) {
                return;
            } else {
                eprintln!("bterm: attachment input backlog full; dropping {event:?}");
                return;
            }
        }
        self.0.push_back(event);
    }
}

fn is_pointer_motion(event: &NativeAttachEvent) -> bool {
    matches!(
        event,
        NativeAttachEvent::PointerAt {
            event: NativePanePointer::Motion { .. },
            ..
        }
    )
}

/// Merge `next` into `last` when both are pointer motion (the latest wins) or scrolling with
/// the same modifiers (the deltas add up) for the same presentation.
fn coalesce_pointer(last: &mut NativeAttachEvent, next: &NativeAttachEvent) -> bool {
    use NativeAttachEvent::PointerAt;
    let (
        PointerAt {
            identity: last_identity,
            point: last_point,
            event: last_event,
        },
        PointerAt {
            identity,
            point,
            event,
        },
    ) = (last, next)
    else {
        return false;
    };
    if *last_identity != *identity {
        return false;
    }
    match (&mut *last_event, event) {
        (NativePanePointer::Motion { .. }, NativePanePointer::Motion { .. }) => {}
        (
            NativePanePointer::Scroll {
                delta_x: last_x,
                delta_y: last_y,
                modifiers: last_modifiers,
            },
            NativePanePointer::Scroll {
                delta_x,
                delta_y,
                modifiers,
            },
        ) if *last_modifiers == *modifiers => {
            *last_x = last_x.saturating_add(*delta_x);
            *last_y = last_y.saturating_add(*delta_y);
            *last_point = *point;
            return true;
        }
        _ => return false,
    }
    // Motion: the latest wins.
    *last_point = *point;
    *last_event = *event;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_cli::attach::NativeAttachHost;
    use bmux_frontend_runtime::presentation::PresentationIdentity;

    fn pointer(
        identity: PresentationIdentity,
        x: f64,
        event: NativePanePointer,
    ) -> NativeAttachEvent {
        NativeAttachEvent::PointerAt {
            identity,
            point: [x, 1.0],
            event,
        }
    }

    /// A full attachment queue holds events back in order instead of failing; motion
    /// coalesces to the latest and scrolling sums; a closed queue drops them.
    #[test]
    fn full_attach_queue_holds_input_back_and_coalesces_pointer_motion() {
        let (handle, host) = NativeAttachHost::channel(80, 24, 1, |_| Ok(())).unwrap();
        let mut filled = 0;
        while handle.offer(NativeAttachEvent::PasteFromClipboard).is_ok() {
            filled += 1;
        }
        assert!(filled > 0);
        let identity = PresentationIdentity {
            epoch: switchy_uuid::Uuid::nil(),
            revision: 1,
            attached_id: switchy_uuid::Uuid::nil(),
            viewport_generation: 1,
        };
        let motion = NativePanePointer::Motion {
            drag: None,
            modifiers: bmux_frontend_runtime::input::Modifiers::default(),
        };
        let scroll = |delta_y| NativePanePointer::Scroll {
            delta_x: 0,
            delta_y,
            modifiers: bmux_frontend_runtime::input::Modifiers::default(),
        };
        let mut backlog = InputBacklog::default();
        for x in 0..50 {
            backlog.deliver(&handle, pointer(identity, f64::from(x), motion));
        }
        assert_eq!(backlog.0.len(), 1, "motion coalesces");
        assert!(matches!(
            backlog.0.back(),
            Some(NativeAttachEvent::PointerAt { point, .. }) if point[0] == 49.0
        ));
        backlog.deliver(&handle, NativeAttachEvent::Close);
        backlog.deliver(&handle, pointer(identity, 3.0, scroll(2)));
        backlog.deliver(&handle, pointer(identity, 4.0, scroll(-5)));
        assert_eq!(backlog.0.len(), 3, "a key between motions keeps its order");
        assert!(matches!(
            backlog.0.back(),
            Some(NativeAttachEvent::PointerAt {
                event: NativePanePointer::Scroll { delta_y: -3, .. },
                ..
            })
        ));
        // Still full: flushing keeps everything, in order.
        backlog.flush(&handle);
        assert_eq!(backlog.0.len(), 3);
        drop(host);
        backlog.flush(&handle);
        assert!(backlog.is_empty());
        backlog.deliver(&handle, NativeAttachEvent::Close);
        assert!(backlog.is_empty(), "nothing waits for an ended attachment");
    }

    #[test]
    fn input_backlog_is_bounded_dropping_motion_first() {
        let identity = PresentationIdentity {
            epoch: switchy_uuid::Uuid::nil(),
            revision: 1,
            attached_id: switchy_uuid::Uuid::nil(),
            viewport_generation: 1,
        };
        let motion = NativePanePointer::Motion {
            drag: None,
            modifiers: bmux_frontend_runtime::input::Modifiers::default(),
        };
        let mut backlog = InputBacklog::default();
        backlog.hold(pointer(identity, 0.0, motion));
        for _ in 1..MAX_INPUT_BACKLOG {
            backlog.hold(NativeAttachEvent::PasteFromClipboard);
        }
        assert_eq!(backlog.0.len(), MAX_INPUT_BACKLOG);
        backlog.hold(NativeAttachEvent::Close);
        assert_eq!(backlog.0.len(), MAX_INPUT_BACKLOG);
        assert!(!backlog.0.iter().any(is_pointer_motion), "motion made room");
        assert!(matches!(backlog.0.back(), Some(NativeAttachEvent::Close)));
        backlog.hold(pointer(identity, 1.0, motion));
        assert!(
            !backlog.0.iter().any(is_pointer_motion),
            "new motion is dropped when full"
        );
    }
}
