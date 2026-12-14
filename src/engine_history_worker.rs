use super::{Event, Input, NativeHistoryRead, NativeSendError, PageSource, RESPONSE_TIMEOUT, ReadHistory, Session, clean};
use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Instant;

const WORK_LIMIT: usize = 4;
const LIVE_EVENT_LIMIT: usize = 256;
const LIVE_TEXT_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub(super) struct HistoryReads {
    pub(super) view: u64,
    next_request: u64,
    jobs: HashMap<u64, HistoryRead>,
    first_page: Option<LiveEvents>,
}

struct HistoryRead {
    thread: String,
    destination: Destination,
    deadline: Instant,
    ready: Arc<AtomicBool>,
}

enum Destination {
    Window { view: u64, visible: Option<String>, older: bool },
    Native(NativeHistoryRead),
}

struct LiveEvents {
    request: u64,
    thread: String,
    bytes: usize,
    events: Vec<Event>,
}

impl HistoryReads {
    pub(super) fn loading_older(&self, thread: &str) -> bool {
        self.jobs
            .values()
            .any(|job| job.thread == thread && matches!(
                &job.destination, Destination::Window { view, older: true, .. } if *view == self.view
            ))
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.jobs
            .values()
            .filter(|job| matches!(&job.destination, Destination::Window { view, .. } if *view == self.view)
                && !job.ready.load(Ordering::Relaxed))
            .map(|job| job.deadline)
            .min()
    }

    fn retire_view(&mut self) -> Vec<Event> {
        self.view += 1;
        self.first_page
            .take()
            .map_or_else(Vec::new, |page| page.events)
    }
}

impl Session<'_> {
    pub(super) fn retire_history_view(&mut self) -> io::Result<()> {
        for event in self.history_reads.get_mut().retire_view() {
            self.output.send(event)?;
        }
        Ok(())
    }

    pub(super) fn retire_opening_history(&mut self, thread: &str) -> io::Result<()> {
        if self.history_reads.get_mut().first_page.as_ref().is_some_and(|page| page.thread == thread) {
            self.retire_history_view()?;
        }
        Ok(())
    }

    pub(super) fn expire_history_reads(&mut self, now: Instant) -> io::Result<()> {
        if self
            .history_reads
            .get_mut()
            .deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            self.retire_history_view()?;
            self.output.send(Event::Finished(
                "Saved history is taking too long. Try reopening the chat.".into(),
            ))?;
        }
        Ok(())
    }

    pub(super) fn send_history_ordered_event(&self, event: Event) -> io::Result<()> {
        let (thread, event_bytes) = match &event {
            Event::Delta { thread, text, .. } => (thread, text.len()),
            Event::TurnAccepted { thread }
            | Event::TurnStartFailed { thread, .. }
            | Event::TurnFinished { thread, .. }
            | Event::FollowupAccepted { thread, .. }
            | Event::GoalLaunched { thread, .. }
            | Event::Goal { thread, .. } => (thread, 0),
            _ => return self.output.send(event),
        };
        let mut work = self.history_reads.borrow_mut();
        let Some(gate) = work
            .first_page
            .as_mut()
            .filter(|gate| &gate.thread == thread)
        else {
            return self.output.send(event);
        };
        // A worker can be blocked in saved metadata I/O. Keep live data bounded
        // instead of letting a busy chat accumulate an unlimited replay buffer.
        if gate.events.len() < LIVE_EVENT_LIMIT && gate.bytes + event_bytes <= LIVE_TEXT_LIMIT {
            gate.bytes += event_bytes;
            gate.events.push(event);
            return Ok(());
        }
        let events = work.retire_view();
        drop(work);
        self.output.send(Event::Finished("Live output arrived while loading saved history. Try reopening the chat to see earlier messages.".into()))?;
        for queued in events {
            self.output.send(queued)?;
        }
        self.output.send(event)
    }

    pub(super) fn build_saved_history(
        &mut self,
        view: u64,
        thread: String,
        older: bool,
        page: PageSource,
    ) -> io::Result<()> {
        if view != self.history_reads.get_mut().view {
            return Ok(());
        }
        let destination = Destination::Window { view, visible: self.thread.clone(), older };
        if let Err((_, error)) = self.queue_history_read(&thread, page, destination) {
            return self.output.send(Event::Finished(clean(&error.to_string(), 400)));
        }
        if !older {
            let reads = self.history_reads.get_mut();
            reads.first_page = Some(LiveEvents {
                request: reads.next_request,
                thread,
                bytes: 0,
                events: Vec::new(),
            });
        }
        Ok(())
    }

    pub(super) fn build_native_history(&mut self, read: NativeHistoryRead, page: PageSource) -> io::Result<()> {
        let thread = read.thread.clone();
        if let Err((Destination::Native(read), error)) = self.queue_history_read(&thread, page, Destination::Native(read)) {
            read.reject(if error.kind() == io::ErrorKind::WouldBlock { NativeSendError::Busy } else { NativeSendError::Unavailable });
        }
        Ok(())
    }

    fn queue_history_read(
        &mut self,
        thread: &str,
        page: PageSource,
        destination: Destination,
    ) -> Result<(), (Destination, io::Error)> {
        let reads = self.history_reads.get_mut();
        if reads.jobs.len() >= WORK_LIMIT {
            return Err((destination, io::Error::new(io::ErrorKind::WouldBlock,
                "Saved history is busy. Try reopening the chat.")));
        }
        reads.next_request += 1;
        let request = reads.next_request;
        let saved = self.replies.clone();
        let archive = self.history_archive.clone();
        let inbox = self.inbox.clone();
        let source = thread.to_owned();
        let ready = Arc::new(AtomicBool::new(false));
        let completed = Arc::clone(&ready);
        let read = move || {
            let result = page.read(&source, &archive, &saved);
            completed.store(true, Ordering::Relaxed);
            let _ = inbox.send(Input::SavedHistory { request, result });
        };
        // If a just-finished goal turn is still being saved, take the archive
        // snapshot after that write. Other reads keep their own workers.
        let queued = if self.checkpoint_work.saving_goal(thread) {
            self.checkpoint_work.queue(read)
        } else {
            thread::Builder::new().name("kraken-saved-history".into()).spawn(read).map(|_| ())
        };
        if let Err(error) = queued {
            return Err((destination, error));
        }
        reads.jobs.insert(
            request,
            HistoryRead {
                thread: thread.to_owned(),
                destination,
                deadline: Instant::now() + RESPONSE_TIMEOUT,
                ready,
            },
        );
        Ok(())
    }

    pub(super) fn saved_history_ready(
        &mut self,
        request: u64,
        result: io::Result<ReadHistory>,
    ) -> io::Result<()> {
        let reads = self.history_reads.get_mut();
        let Some(job) = reads.jobs.remove(&request) else {
            return Ok(());
        };
        let (view, visible, older) = match job.destination {
            Destination::Window { view, visible, older } => (view, visible, older),
            Destination::Native(read) => return self.native_history_ready(read, result),
        };
        if view != reads.view || self.thread != visible {
            return Ok(());
        }
        let live = reads.first_page.take_if(|gate| gate.request == request);
        match result {
            Ok(ReadHistory::Fetch(cursor)) => {
                return self.request_codex_history(job.thread, older, view, Some(&cursor));
            }
            Ok(ReadHistory::OpenClaude { session, workspace, page, next, edit }) => {
                self.claude_history_opened(job.thread, session, workspace, page, next, edit)?;
            }
            Ok(ReadHistory::Page(page, next)) => self.output.send(Event::History {
                thread: job.thread,
                older,
                page,
                next,
            })?,
            Err(error) => self
                .output
                .send(Event::Finished(clean(&error.to_string(), 400)))?,
        }
        if let Some(live) = live {
            for event in live.events {
                self.output.send(event)?;
            }
        }
        Ok(())
    }
}
