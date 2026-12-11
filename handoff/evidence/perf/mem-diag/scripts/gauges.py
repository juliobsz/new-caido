"""Local diagnostic patch (not product code) for a copy of the a6d2546 core:
adds read-only capture queue gauges -- current/peak queued body bytes (existing
counters) and current/peak queued writer messages (new counters incremented on
successful enqueue, decremented on dequeue) -- exposed as
`WorkbenchCore::capture_queue_gauges()`."""
import pathlib, sys

src = pathlib.Path(sys.argv[1]) / "crates" / "workbench-core" / "src"

def patch(rel, old, new):
    p = src / rel
    s = p.read_text(encoding="utf-8")
    if s.count(old) != 1:
        raise SystemExit(f"{rel}: expected one match of {old[:50]!r}, found {s.count(old)}")
    p.write_text(s.replace(old, new), encoding="utf-8", newline="")

patch("capture/writer.rs",
"""    queued_bytes: AtomicUsize,
    peak_queued_bytes: AtomicUsize,
}""",
"""    queued_bytes: AtomicUsize,
    peak_queued_bytes: AtomicUsize,
    queued_messages: AtomicUsize,
    peak_queued_messages: AtomicUsize,
}""")
patch("capture/writer.rs",
"""            queued_bytes: AtomicUsize::new(0),
            peak_queued_bytes: AtomicUsize::new(0),
        })""",
"""            queued_bytes: AtomicUsize::new(0),
            peak_queued_bytes: AtomicUsize::new(0),
            queued_messages: AtomicUsize::new(0),
            peak_queued_messages: AtomicUsize::new(0),
        })""")
patch("capture/writer.rs",
"""    fn add_queued(&self, bytes: usize) {""",
"""    /// Diagnostic gauges: (queued bytes, peak bytes, queued messages, peak messages).
    pub(crate) fn queue_gauges(&self) -> (usize, usize, usize, usize) {
        (
            self.queued_bytes.load(Ordering::Acquire),
            self.peak_queued_bytes.load(Ordering::Acquire),
            self.queued_messages.load(Ordering::Acquire),
            self.peak_queued_messages.load(Ordering::Acquire),
        )
    }

    pub(crate) fn add_message(&self) {
        let now = self.queued_messages.fetch_add(1, Ordering::AcqRel) + 1;
        self.peak_queued_messages.fetch_max(now, Ordering::AcqRel);
    }

    pub(crate) fn sub_message(&self) {
        self.queued_messages.fetch_sub(1, Ordering::AcqRel);
    }

    fn add_queued(&self, bytes: usize) {""")
patch("capture/writer.rs",
"""    async fn send(&self, cmd: WriterCommand) -> Result<(), String> {
        self.await_progress(self.tx.send(cmd))
            .await?
            .map_err(|_| "capture writer stopped".to_string())
    }""",
"""    async fn send(&self, cmd: WriterCommand) -> Result<(), String> {
        let sent = self
            .await_progress(self.tx.send(cmd))
            .await?
            .map_err(|_| "capture writer stopped".to_string());
        if sent.is_ok() {
            self.health.add_message();
        }
        sent
    }""")
patch("capture/writer.rs",
"""    while let Some(cmd) = rx.blocking_recv() {""",
"""    while let Some(cmd) = rx.blocking_recv() {
        health.sub_message();""")
patch("capture/mod.rs",
"""    pub(crate) fn take_wake(&mut self) -> Option<CaptureWake> {""",
"""    pub(crate) fn queue_gauges(&self) -> (usize, usize, usize, usize) {
        self.health.queue_gauges()
    }

    pub(crate) fn take_wake(&mut self) -> Option<CaptureWake> {""")
patch("lib.rs",
"""    pub fn take_capture_wake(&mut self) -> Option<CaptureWake> {""",
"""    /// Diagnostic (local build only): (queued bytes, peak bytes, queued
    /// messages, peak messages) of the active capture's writer queue.
    pub fn capture_queue_gauges(&self) -> Option<(usize, usize, usize, usize)> {
        self.capture.as_ref().map(ActiveCapture::queue_gauges)
    }

    pub fn take_capture_wake(&mut self) -> Option<CaptureWake> {""")
print("patched")
