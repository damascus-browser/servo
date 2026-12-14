/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::{JSContext, NoGC};
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_weak_referenceable_dom_object;
use stylo_atoms::Atom;

use crate::dom::bindings::buffer_source::get_buffer_source_slice;
use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::ReadyState as MediaSourceReadyState;
use crate::dom::bindings::codegen::Bindings::SourceBufferBinding::{
    AppendMode, SourceBufferMethods,
};
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::media::cenc::{self, CencOutcome, CencStreamState};
use crate::dom::media::mediasource::{MediaSource, SegmentTimingParser};
use crate::dom::timeranges::{TimeRanges, TimeRangesContainer};

#[dom_struct]
pub(crate) struct SourceBuffer {
    eventtarget: EventTarget,
    media_source: Dom<MediaSource>,
    mime_type: DomRefCell<String>,
    mode: Cell<AppendMode>,
    updating: Cell<bool>,
    removed: Cell<bool>,
    timestamp_offset: Cell<f64>,
    append_window_start: Cell<f64>,
    append_window_end: Cell<f64>,
    buffered_ranges: DomRefCell<TimeRangesContainer>,
    #[no_trace]
    timing_parser: DomRefCell<SegmentTimingParser>,
    update_generation: Cell<u64>,
    /// ISO/IEC 23001-7 (`cenc`) protection state of this byte stream.
    #[no_trace]
    #[ignore_malloc_size_of = "plain data, bounded by track count"]
    cenc_state: DomRefCell<CencStreamState>,
    /// Appended media segments that are waiting for a content key, in append order.
    pending_encrypted: DomRefCell<VecDeque<Vec<u8>>>,
    /// Whether `waitingforkey` has been fired for the current wait.
    waiting_for_key: Cell<bool>,
}

impl SourceBuffer {
    pub(crate) fn new_inherited(media_source: &MediaSource, mime_type: String) -> Self {
        Self {
            eventtarget: EventTarget::new_inherited(),
            media_source: Dom::from_ref(media_source),
            mime_type: DomRefCell::new(mime_type),
            mode: Cell::new(AppendMode::Segments),
            updating: Cell::new(false),
            removed: Cell::new(false),
            timestamp_offset: Cell::new(0.0),
            append_window_start: Cell::new(0.0),
            append_window_end: Cell::new(f64::INFINITY),
            buffered_ranges: DomRefCell::new(TimeRangesContainer::default()),
            timing_parser: DomRefCell::new(SegmentTimingParser::default()),
            update_generation: Cell::new(0),
            cenc_state: DomRefCell::new(CencStreamState::default()),
            pending_encrypted: DomRefCell::new(VecDeque::new()),
            waiting_for_key: Cell::new(false),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        media_source: &MediaSource,
        mime_type: String,
    ) -> DomRoot<Self> {
        reflect_weak_referenceable_dom_object(
            cx,
            Rc::new(Self::new_inherited(media_source, mime_type)),
            global,
        )
    }

    pub(crate) fn is_updating(&self) -> bool {
        self.updating.get()
    }

    pub(crate) fn mark_removed(&self) {
        self.removed.set(true);
        self.updating.set(false);
        self.update_generation
            .set(self.update_generation.get().wrapping_add(1));
    }

    pub(crate) fn buffered_snapshot(&self) -> TimeRangesContainer {
        self.buffered_ranges.borrow().clone()
    }

    pub(crate) fn has_pending_encrypted(&self) -> bool {
        !self.pending_encrypted.borrow().is_empty()
    }

    /// Run an appended chunk through the CENC depackager and forward the (clear) bytes to the
    /// media element, holding segments back while their content key is unavailable.
    /// <https://w3c.github.io/encrypted-media/#initdata-encountered> and
    /// <https://w3c.github.io/encrypted-media/#wait-for-key>.
    ///
    /// Enforces a hard upper bound on queued undecrypted bytes/chunks (`32 MiB` / `256` chunks)
    /// so a page that never supplies a key cannot exhaust renderer memory (Fable P2-8).
    fn submit_media_bytes(&self, bytes: Vec<u8>) -> Fallible<()> {
        const MAX_PENDING_ENCRYPTED_BYTES: usize = 32 * 1024 * 1024;
        const MAX_PENDING_ENCRYPTED_CHUNKS: usize = 256;
        {
            let queue = self.pending_encrypted.borrow();
            let queued_bytes: usize = queue.iter().map(Vec::len).sum();
            if queue.len() >= MAX_PENDING_ENCRYPTED_CHUNKS ||
                queued_bytes.saturating_add(bytes.len()) > MAX_PENDING_ENCRYPTED_BYTES
            {
                return Err(Error::QuotaExceeded {
                    quota: Some(script_bindings::num::Finite::wrap(
                        MAX_PENDING_ENCRYPTED_BYTES as f64,
                    )),
                    requested: Some(script_bindings::num::Finite::wrap(
                        queued_bytes.saturating_add(bytes.len()) as f64,
                    )),
                });
            }
        }
        self.pending_encrypted.borrow_mut().push_back(bytes);
        self.retry_pending_encrypted();
        Ok(())
    }

    /// Process queued segments in order until one still lacks its key.
    pub(crate) fn retry_pending_encrypted(&self) {
        let media_element = self.media_source.media_element();
        let key_for = |kid: &[u8; 16]| {
            media_element
                .as_ref()
                .and_then(|element| element.content_key_for(kid))
        };
        loop {
            let Some(mut bytes) = self.pending_encrypted.borrow_mut().pop_front() else {
                self.waiting_for_key.set(false);
                return;
            };
            let outcome = cenc::process_chunk(&mut bytes, &mut self.cenc_state.borrow_mut(), &key_for);
            match outcome {
                CencOutcome::Clear | CencOutcome::Decrypted { .. } => {
                    self.media_source.push_bytes_to_media_element(bytes);
                },
                CencOutcome::ProtectedInit { init_data } => {
                    self.media_source.push_bytes_to_media_element(bytes);
                    if let Some(element) = media_element.as_ref() {
                        element.queue_encrypted_event("cenc", init_data);
                    }
                },
                CencOutcome::NeedKey { .. } => {
                    self.pending_encrypted.borrow_mut().push_front(bytes);
                    if !self.waiting_for_key.replace(true) &&
                        let Some(element) = media_element.as_ref()
                    {
                        element.queue_waitingforkey_event();
                    }
                    return;
                },
                CencOutcome::Unsupported(reason) => {
                    warn!("Dropping undecryptable media segment: {reason}");
                    if let Some(element) = media_element.as_ref() {
                        element.report_encrypted_media_error(reason);
                    }
                },
            }
        }
    }

    fn ensure_attached_and_not_updating(&self) -> Fallible<()> {
        if self.removed.get() || self.media_source.ready_state() == MediaSourceReadyState::Closed {
            return Err(Error::InvalidState(Some(
                "SourceBuffer has been removed from its parent MediaSource".into(),
            )));
        }
        if self.updating.get() {
            return Err(Error::InvalidState(Some(
                "SourceBuffer is currently updating".into(),
            )));
        }
        Ok(())
    }

    fn queue_update_lifecycle(&self, generation: u64) {
        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(mse_source_buffer_update_end: move |cx| {
                let this = this.root();
                if this.update_generation.get() != generation || this.removed.get() {
                    return;
                }
                this.updating.set(false);
                this.upcast::<EventTarget>()
                    .fire_event(cx, Atom::from("update"));
                this.upcast::<EventTarget>()
                    .fire_event(cx, Atom::from("updateend"));
            }));
    }
}

impl SourceBufferMethods<crate::DomTypeHolder> for SourceBuffer {
    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-mode>
    fn Mode(&self) -> AppendMode {
        self.mode.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-mode>
    fn SetMode(&self, value: AppendMode) -> Fallible<()> {
        self.ensure_attached_and_not_updating()?;
        if self.media_source.ready_state() == MediaSourceReadyState::Ended {
            self.media_source.reopen_for_append();
        }
        self.mode.set(value);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-updating>
    fn Updating(&self) -> bool {
        self.updating.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-buffered>
    fn GetBuffered(&self, cx: &mut JSContext) -> Fallible<DomRoot<TimeRanges>> {
        if self.removed.get() {
            return Err(Error::InvalidState(Some(
                "SourceBuffer has been removed from its parent MediaSource".into(),
            )));
        }
        let mut ranges = self.buffered_ranges.borrow().clone();
        if let Some(player_ranges) = self.media_source.player_buffered_ranges() {
            for (start, end) in player_ranges {
                let _ = ranges.add(start, end);
            }
        }
        let global = self.global();
        Ok(TimeRanges::new(cx, global.as_window(), ranges))
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-timestampoffset>
    fn TimestampOffset(&self) -> Finite<f64> {
        Finite::wrap(self.timestamp_offset.get())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-timestampoffset>
    fn SetTimestampOffset(&self, value: Finite<f64>) -> Fallible<()> {
        self.ensure_attached_and_not_updating()?;
        if self.media_source.ready_state() == MediaSourceReadyState::Ended {
            self.media_source.reopen_for_append();
        }
        self.timestamp_offset.set(*value);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowstart>
    fn AppendWindowStart(&self) -> Finite<f64> {
        Finite::wrap(self.append_window_start.get())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowstart>
    fn SetAppendWindowStart(&self, value: Finite<f64>) -> Fallible<()> {
        self.ensure_attached_and_not_updating()?;
        let val = *value;
        if val < 0.0 || val >= self.append_window_end.get() {
            return Err(Error::Type(
                c"appendWindowStart must be >= 0 and < appendWindowEnd".to_owned(),
            ));
        }
        self.append_window_start.set(val);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowend>
    fn AppendWindowEnd(&self) -> f64 {
        self.append_window_end.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowend>
    fn SetAppendWindowEnd(&self, value: f64) -> Fallible<()> {
        self.ensure_attached_and_not_updating()?;
        if value.is_nan() || value <= self.append_window_start.get() {
            return Err(Error::Type(
                c"appendWindowEnd must be > appendWindowStart and not NaN".to_owned(),
            ));
        }
        self.append_window_end.set(value);
        Ok(())
    }

    event_handler!(updatestart, GetOnupdatestart, SetOnupdatestart);
    event_handler!(update, GetOnupdate, SetOnupdate);
    event_handler!(updateend, GetOnupdateend, SetOnupdateend);
    event_handler!(error, GetOnerror, SetOnerror);
    event_handler!(abort, GetOnabort, SetOnabort);

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendbuffer>
    fn AppendBuffer(&self, no_gc: &NoGC, data: ArrayBufferViewOrArrayBuffer) -> Fallible<()> {
        self.ensure_attached_and_not_updating()?;
        if self.media_source.ready_state() == MediaSourceReadyState::Ended {
            self.media_source.reopen_for_append();
        }

        let bytes = get_buffer_source_slice(&data, no_gc).to_vec();

        self.updating.set(true);
        let generation = self.update_generation.get().wrapping_add(1);
        self.update_generation.set(generation);

        // Queue `updatestart` synchronously before completion.
        let this_start = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(mse_source_buffer_update_start: move |cx| {
                let this = this_start.root();
                if this.removed.get() {
                    return;
                }
                this.upcast::<EventTarget>()
                    .fire_event(cx, Atom::from("updatestart"));
            }));

        if !bytes.is_empty() {
            // Parse container timestamps (ISO-BMFF fMP4 / EBML WebM) so `buffered` TimeRanges
            // reflect appended media segments accurately alongside GStreamer playback.
            let ts_offset = self.timestamp_offset.get();
            let win_start = self.append_window_start.get();
            let win_end = self.append_window_end.get();
            if let Some((seg_start, seg_end, maybe_dur)) =
                self.timing_parser.borrow_mut().ingest(&bytes)
            {
                let start = (seg_start + ts_offset).max(win_start);
                let end = (seg_end + ts_offset).min(win_end);
                if end > start {
                    let _ = self.buffered_ranges.borrow_mut().add(start, end);
                    self.media_source.maybe_update_duration_from_segment(end, maybe_dur);
                }
            }
            // Decrypt CENC-protected segments (if any), then push the media bytes into the
            // attached HTMLMediaElement's GStreamer appsrc.
            self.submit_media_bytes(bytes)?;
        }

        self.queue_update_lifecycle(generation);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-abort>
    fn Abort(&self) -> Fallible<()> {
        if self.removed.get() || self.media_source.ready_state() != MediaSourceReadyState::Open {
            return Err(Error::InvalidState(Some(
                "SourceBuffer.abort() requires parent MediaSource readyState === 'open'".into(),
            )));
        }
        let was_updating = self.updating.get();
        if was_updating {
            self.updating.set(false);
            self.update_generation
                .set(self.update_generation.get().wrapping_add(1));
            let this = Trusted::new(self);
            self.global()
                .task_manager()
                .media_element_task_source()
                .queue(task!(mse_source_buffer_abort: move |cx| {
                    let this = this.root();
                    if this.removed.get() {
                        return;
                    }
                    this.upcast::<EventTarget>()
                        .fire_event(cx, Atom::from("abort"));
                    this.upcast::<EventTarget>()
                        .fire_event(cx, Atom::from("updateend"));
                }));
        }
        self.append_window_start.set(0.0);
        self.append_window_end.set(f64::INFINITY);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-changetype>
    fn ChangeType(&self, type_: DOMString) -> Fallible<()> {
        let mime = type_.str();
        if mime.trim().is_empty() {
            return Err(Error::Type(c"MIME type must not be empty".to_owned()));
        }
        self.ensure_attached_and_not_updating()?;
        if !MediaSource::is_mime_supported(&mime) {
            return Err(Error::NotSupported(Some(format!(
                "Unsupported SourceBuffer MIME type: {}",
                mime.as_ref()
            ))));
        }
        if self.media_source.ready_state() == MediaSourceReadyState::Ended {
            self.media_source.reopen_for_append();
        }
        *self.mime_type.borrow_mut() = mime.to_owned();
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-remove>
    fn Remove(&self, start: Finite<f64>, end: f64) -> Fallible<()> {
        self.ensure_attached_and_not_updating()?;
        let start_val = *start;
        let duration = self.media_source.duration_value();
        if start_val < 0.0 || (duration.is_finite() && start_val > duration) {
            return Err(Error::Type(
                c"remove() start must be >= 0 and <= duration".to_owned(),
            ));
        }
        if end.is_nan() || end <= start_val {
            return Err(Error::Type(
                c"remove() end must be > start and not NaN".to_owned(),
            ));
        }
        if self.media_source.ready_state() == MediaSourceReadyState::Ended {
            self.media_source.reopen_for_append();
        }

        self.updating.set(true);
        let generation = self.update_generation.get().wrapping_add(1);
        self.update_generation.set(generation);

        let this_start = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(mse_source_buffer_remove_start: move |cx| {
                let this = this_start.root();
                if this.removed.get() {
                    return;
                }
                this.upcast::<EventTarget>()
                    .fire_event(cx, Atom::from("updatestart"));
            }));

        self.buffered_ranges.borrow_mut().remove(start_val, end);
        self.queue_update_lifecycle(generation);
        Ok(())
    }
}
