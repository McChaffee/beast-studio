//! Audio devices that stopped while in use: unplugged, disabled, or (on Windows) no longer
//! the default device. The stream's error callback reports the loss here; the control and UI
//! threads read it through [`crate::EngineStats::device_losses`].
//!
//! `cpal` does not say for every error whether the stream goes on. So a report counts only
//! while the stream stays quiet: each data callback bumps the stream's [`Beat`], and a stream
//! that keeps calling back after its report is taken off the list again.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// An audio device that stopped working. Gone from the list once the device is opened again.
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceLoss {
    /// The audio input that stopped, by name; `None` = the output, so nothing is heard and the
    /// transport stands still.
    pub input: Option<String>,
    /// What the audio system said.
    pub reason: String,
}

impl DeviceLoss {
    pub fn message(&self) -> String {
        let reason = self.reason.trim_end_matches('.');
        match &self.input {
            None => format!("The audio output stopped: {reason}"),
            Some(name) => format!("The audio input \"{name}\" stopped: {reason}"),
        }
    }
}

/// Counts a stream's data callbacks. Real-time safe.
#[derive(Clone, Default)]
pub(crate) struct Beat(Arc<AtomicU64>);

impl Beat {
    pub fn tick(&self) {
        self.0.fetch_add(1, Relaxed);
    }
}

/// Callbacks after a report that show the stream is still running. More than the few that may
/// already be under way.
const ALIVE_AFTER: u64 = 16;

struct Entry {
    loss: DeviceLoss,
    beat: Beat,
    at: u64,
}

/// The losses of one engine. Cheap to clone; clones share the list.
#[derive(Clone, Default)]
pub(crate) struct Losses(Arc<Mutex<Vec<Entry>>>);

impl Losses {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Entry>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Notes a loss; the first report of a device stands until it is cleared.
    pub fn report(&self, loss: DeviceLoss, beat: &Beat) {
        let mut list = self.lock();
        if list.iter().all(|e| e.loss.input != loss.input) {
            let at = beat.0.load(Relaxed);
            let beat = beat.clone();
            list.push(Entry { loss, beat, at });
        }
    }

    /// The error callback of a stream (`input`: its name, `None` for the output). Takes a lock
    /// only for errors that can end the stream.
    pub fn on_error(&self, input: Option<&str>, e: &cpal::Error, beat: &Beat) {
        if can_end_stream(e.kind()) {
            let loss = DeviceLoss {
                input: input.map(String::from),
                reason: e.to_string(),
            };
            self.report(loss, beat);
        }
    }

    /// This device was opened again.
    pub fn clear(&self, input: Option<&str>) {
        self.lock().retain(|e| e.loss.input.as_deref() != input);
    }

    pub fn clear_all(&self) {
        self.lock().clear();
    }

    pub fn list(&self) -> Vec<DeviceLoss> {
        let mut list = self.lock();
        list.retain(|e| e.beat.0.load(Relaxed) < e.at + ALIVE_AFTER);
        list.iter().map(|e| e.loss.clone()).collect()
    }
}

/// False for the errors that `cpal` documents as leaving the stream running. Everything else,
/// new kinds included, may have ended it.
fn can_end_stream(kind: cpal::ErrorKind) -> bool {
    use cpal::ErrorKind::*;
    !matches!(kind, DeviceChanged | RealtimeDenied | Xrun)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::{Error, ErrorKind};

    #[test]
    fn only_errors_that_can_end_a_stream_are_losses() {
        let beat = Beat::default();
        for kind in [
            ErrorKind::DeviceChanged,
            ErrorKind::RealtimeDenied,
            ErrorKind::Xrun,
        ] {
            let l = Losses::default();
            l.on_error(None, &Error::new(kind), &beat);
            assert!(l.list().is_empty(), "{kind:?}");
        }
        for kind in [
            ErrorKind::DeviceNotAvailable,
            ErrorKind::StreamInvalidated,
            ErrorKind::HostUnavailable,
            ErrorKind::BackendError,
            ErrorKind::Other,
        ] {
            let l = Losses::default();
            l.on_error(None, &Error::new(kind), &beat);
            assert_eq!(l.list().len(), 1, "{kind:?}");
        }
    }

    #[test]
    fn a_stream_that_goes_on_is_not_lost() {
        let (l, beat) = (Losses::default(), Beat::default());
        l.on_error(None, &Error::new(ErrorKind::BackendError), &beat);
        beat.tick(); // one already under way
        assert_eq!(l.list().len(), 1);
        for _ in 0..ALIVE_AFTER {
            beat.tick();
        }
        assert!(l.list().is_empty());
    }

    #[test]
    fn each_device_is_listed_once_and_cleared_on_its_own() {
        let (l, beat) = (Losses::default(), Beat::default());
        let gone = Error::new(ErrorKind::DeviceNotAvailable);
        l.on_error(None, &gone, &beat);
        l.on_error(None, &gone, &beat);
        l.on_error(Some("Mic: In 1"), &gone, &beat);
        assert_eq!(l.list().len(), 2);
        assert!(l.list()[1].message().contains("\"Mic: In 1\""));
        l.clear(None);
        assert_eq!(l.list().len(), 1);
        l.clear_all();
        assert!(l.list().is_empty());
    }
}
