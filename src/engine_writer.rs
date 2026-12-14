use serde_json::Value;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::process::ChildStdin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const QUEUE_CAPACITY: usize = 8;
pub(super) const CODEX_FRAME_LIMIT: usize = 8 * 1024 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct ProviderWriter {
    queue: SyncSender<Frame>,
    cancelled: Arc<AtomicBool>,
    limit: usize,
    wire_order: Arc<Mutex<()>>,
}

struct Frame {
    bytes: Vec<u8>,
    deadline: Instant,
    receipt: WriteReceipt,
}

#[derive(Default)]
pub(super) struct WriteReceipt(Option<Box<dyn FnOnce(bool) + Send>>);

impl WriteReceipt {
    pub(super) fn new(report: impl FnOnce(bool) + Send + 'static) -> Self {
        Self(Some(Box::new(report)))
    }

    fn reported(&mut self, written: bool) {
        if let Some(report) = self.0.take() {
            report(written);
        }
    }
}

impl Drop for WriteReceipt {
    fn drop(&mut self) {
        self.reported(false);
    }
}

impl ProviderWriter {
    pub(super) fn start(
        mut stdin: ChildStdin,
        name: &str,
        limit: usize,
        on_failure: impl FnOnce(io::Error) + Send + 'static,
    ) -> io::Result<Self> {
        let fd = stdin.as_raw_fd();
        // The writer owns this descriptor until it exits.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let (queue, frames) = mpsc::sync_channel::<Frame>(QUEUE_CAPACITY);
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancelled);
        let wire_order = Arc::new(Mutex::new(()));
        let order = Arc::clone(&wire_order);
        thread::Builder::new().name(name.into()).spawn(move || {
            while let Ok(frame) = frames.recv() {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if let Err(error) = write_frame(&mut stdin, frame, &stop, &order) {
                    if !stop.load(Ordering::Relaxed) {
                        on_failure(error);
                    }
                    break;
                }
            }
        })?;
        Ok(Self {
            queue,
            cancelled,
            limit,
            wire_order,
        })
    }

    pub(super) fn wire_order(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.wire_order)
    }

    pub(super) fn send_with_receipt(
        &self,
        packet: &Value,
        receipt: WriteReceipt,
    ) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(packet)?;
        if bytes.len() >= self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Provider input is too large.",
            ));
        }
        bytes.push(b'\n');
        let frame = Frame {
            bytes,
            deadline: Instant::now() + WRITE_TIMEOUT,
            receipt,
        };
        self.queue.try_send(frame).map_err(|error| match error {
            TrySendError::Full(_) => io::Error::new(
                io::ErrorKind::WouldBlock,
                "Provider input is backed up. Try again.",
            ),
            TrySendError::Disconnected(_) => {
                io::Error::new(io::ErrorKind::BrokenPipe, "Provider input closed.")
            }
        })
    }
}

impl Drop for ProviderWriter {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

fn write_frame(
    stdin: &mut ChildStdin,
    mut frame: Frame,
    cancelled: &AtomicBool,
    order: &Mutex<()>,
) -> io::Result<()> {
    let mut bytes = frame.bytes.as_slice();
    let mut pipe = libc::pollfd {
        fd: stdin.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    while !bytes.is_empty() && !cancelled.load(Ordering::Relaxed) {
        let remaining = frame.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Provider stopped reading its input.",
            ));
        }
        let result = {
            // The reader takes the same lock before forwarding responses. A
            // child reacting to this final write cannot overtake its receipt.
            let _wire = order.lock().expect("provider wire order");
            let result = stdin.write(bytes);
            if result.as_ref().is_ok_and(|written| *written == bytes.len()) {
                frame.receipt.reported(true);
            }
            result
        };
        match result {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                // Wake periodically so dropping the provider also closes a full pipe.
                let timeout = remaining.as_millis().clamp(1, 100) as libc::c_int;
                if unsafe { libc::poll(&mut pipe, 1, timeout) } < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
