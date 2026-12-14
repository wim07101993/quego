//! Decoding audio files on background threads.
//!
//! Decoding and resampling one song takes seconds, and a show holds dozens of them. Done on
//! the thread that drives the user interface, adding a batch of files or opening a show
//! froze the window until the last one was in. The controller hands files to a
//! [`ClipLoader`] instead, and picks the finished clips up on its next tick.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crossbeam_channel::{Receiver, Sender};

use crate::audio::clip::AudioClip;
use crate::audio::decode::load_clip;
use crate::error::{Error, Result};

/// Most files decoded at once.
///
/// A file being decoded is briefly held twice over, at its own rate and at the device's,
/// so this bounds memory as much as it does CPU.
const MAX_DECODE_THREADS: usize = 4;

/// A file the loader has finished with.
pub(crate) struct LoadedFile {
    /// The file, as it was requested.
    pub path: PathBuf,
    /// The sample rate it was decoded to.
    pub rate: u32,
    /// The clip, or why there is none.
    pub result: Result<AudioClip>,
    generation: u64,
}

struct LoadJob {
    path: PathBuf,
    rate: u32,
    generation: u64,
}

/// Decodes audio files on a small pool of background threads.
pub(crate) struct ClipLoader {
    jobs: Sender<LoadJob>,
    finished: Receiver<LoadedFile>,
    /// Bumped to cancel everything requested so far. Jobs carry the value they were
    /// requested under, and anything older than the current value is skipped or dropped.
    generation: Arc<AtomicU64>,
}

impl ClipLoader {
    /// Start the decoding threads.
    ///
    /// One core is left free, so the audio callback and the window are never starved.
    pub fn new() -> Self {
        let (jobs, queue) = crossbeam_channel::unbounded::<LoadJob>();
        let (done, finished) = crossbeam_channel::unbounded();
        let generation = Arc::new(AtomicU64::new(0));

        let threads = std::thread::available_parallelism()
            .map_or(1, |cores| cores.get().saturating_sub(1))
            .clamp(1, MAX_DECODE_THREADS);
        for _ in 0..threads {
            let queue = queue.clone();
            let done = done.clone();
            let generation = Arc::clone(&generation);
            std::thread::Builder::new()
                .name("quego-decode".to_string())
                .spawn(move || {
                    for job in queue {
                        if job.generation != generation.load(Ordering::Relaxed) {
                            continue;
                        }
                        // A decoder bug on one malformed file must not take the thread
                        // with it: the controller would wait for that file forever.
                        let result =
                            catch_unwind(AssertUnwindSafe(|| load_clip(&job.path, job.rate)))
                                .unwrap_or_else(|_| {
                                    Err(Error::Decode {
                                        path: job.path.clone(),
                                        message: "the decoder crashed on this file".to_string(),
                                    })
                                });
                        let file = LoadedFile {
                            path: job.path,
                            rate: job.rate,
                            result,
                            generation: job.generation,
                        };
                        // The loader is gone, so nobody wants the rest of the queue either.
                        if done.send(file).is_err() {
                            break;
                        }
                    }
                })
                .expect("cannot start an audio decoding thread");
        }

        Self {
            jobs,
            finished,
            generation,
        }
    }

    /// Queue `path` to be decoded at `rate`.
    pub fn request(&self, path: PathBuf, rate: u32) {
        let generation = self.generation.load(Ordering::Relaxed);
        // Cannot fail: the decoding threads hold the queue for as long as the loader lives.
        let _ = self.jobs.send(LoadJob {
            path,
            rate,
            generation,
        });
    }

    /// Forget every file requested so far: queued ones are skipped, and the ones already
    /// being decoded are thrown away when they finish.
    pub fn cancel_all(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// A finished file, if one is waiting.
    pub fn try_finished(&self) -> Option<LoadedFile> {
        self.finished.try_iter().find(|file| self.is_current(file))
    }

    /// Wait for the next finished file.
    ///
    /// `None` only if every decoding thread has died, so that nothing more can arrive.
    pub fn wait_finished(&self) -> Option<LoadedFile> {
        self.finished.iter().find(|file| self.is_current(file))
    }

    fn is_current(&self, file: &LoadedFile) -> bool {
        file.generation == self.generation.load(Ordering::Relaxed)
    }
}

impl Drop for ClipLoader {
    fn drop(&mut self) {
        // Lets the threads skip whatever is still queued and wind down.
        self.cancel_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quego_test_support::write_cue_wav;

    fn temp_dir(name: &str) -> PathBuf {
        quego_test_support::empty_temp_dir(&format!("quego-loader-{name}"))
    }

    #[test]
    fn decodes_requested_files() {
        let dir = temp_dir("decodes");
        let paths: Vec<PathBuf> = (0..6)
            .map(|index| {
                let path = dir.join(format!("cue{index}.wav"));
                write_cue_wav(&path, 0.1);
                path
            })
            .collect();

        let loader = ClipLoader::new();
        for path in &paths {
            loader.request(path.clone(), 48_000);
        }
        let mut seen: Vec<PathBuf> = (0..paths.len())
            .map(|_| {
                let file = loader.wait_finished().expect("a file comes back");
                assert_eq!(file.rate, 48_000);
                assert_eq!(file.result.expect("it decodes").sample_rate, 48_000);
                file.path
            })
            .collect();
        seen.sort();
        assert_eq!(seen, paths, "every file comes back, once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reports_failures_as_results() {
        let loader = ClipLoader::new();
        loader.request(PathBuf::from("/nonexistent/quego/nope.wav"), 48_000);
        let file = loader.wait_finished().unwrap();
        assert!(matches!(file.result, Err(Error::Io { .. })));
    }

    #[test]
    fn cancelled_files_never_come_back() {
        let dir = temp_dir("cancel");
        let stale = dir.join("stale.wav");
        let wanted = dir.join("wanted.wav");
        write_cue_wav(&stale, 0.1);
        write_cue_wav(&wanted, 0.1);

        let loader = ClipLoader::new();
        for _ in 0..8 {
            loader.request(stale.clone(), 48_000);
        }
        loader.cancel_all();
        loader.request(wanted.clone(), 48_000);

        assert_eq!(loader.wait_finished().unwrap().path, wanted);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            loader.try_finished().is_none(),
            "nothing stale is delivered"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
