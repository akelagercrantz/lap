//! Coordinates latency-sensitive previews with background CPU work.
//!
//! Preview guards pause new thumbnail and embedding stages, then keep them
//! paused through a short cooldown. Work already running is not interrupted.
//! RAW previews use the process's available parallelism minus UI headroom.
//!
//! Preview paths must never call [`run_background_blocking`], or they would
//! wait for their own pause guard.

use once_cell::sync::Lazy;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Semaphore, watch};
// Tokio's `Instant`, not std's, so the cooldown honours a paused test clock.
use tokio::time::Instant;

/// Prevents background work from restarting between rapidly requested previews.
const BACKGROUND_RESUME_COOLDOWN: Duration = Duration::from_millis(750);

fn raw_preview_threads_for(available: usize) -> usize {
    let reserved_for_ui = if available <= 4 { 1 } else { 2 };
    available.saturating_sub(reserved_for_ui).max(1)
}

/// RAW preview team size. Reserves one logical CPU when 2–4 are available and
/// two above that; a single-CPU process necessarily shares it.
pub fn raw_preview_threads() -> usize {
    static RAW_PREVIEW_THREADS: Lazy<usize> = Lazy::new(|| {
        let available = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        raw_preview_threads_for(available)
    });

    *RAW_PREVIEW_THREADS
}

/// Process-wide thumbnail generation budget. Use the same available-CPU
/// calculation as the RAW preview OpenMP team, including its UI headroom.
static THUMBNAIL_GENERATION_PERMITS: Lazy<Arc<Semaphore>> =
    Lazy::new(|| Arc::new(Semaphore::new(raw_preview_threads())));

#[derive(Clone, Copy)]
struct PauseState {
    active_previews: usize,
    resume_at: Option<Instant>,
}

/// Atomically published pause count and cooldown deadline.
static BACKGROUND_PAUSE: Lazy<watch::Sender<PauseState>> = Lazy::new(|| {
    watch::channel(PauseState {
        active_previews: 0,
        resume_at: None,
    })
    .0
});

/// Pauses new background stages while this guard exists, then starts the
/// cooldown. Acquire it at the preview entry point so queued previews count.
pub fn pause_background_work() -> BackgroundPauseGuard {
    BACKGROUND_PAUSE.send_modify(|state| {
        state.active_previews += 1;
        state.resume_at = None;
    });
    BackgroundPauseGuard
}

#[must_use = "background work is paused only while this guard is held"]
pub struct BackgroundPauseGuard;

impl Drop for BackgroundPauseGuard {
    fn drop(&mut self) {
        BACKGROUND_PAUSE.send_modify(|state| {
            debug_assert!(state.active_previews > 0);
            state.active_previews -= 1;
            // Publish idle and its cooldown together so waiters cannot slip through.
            if state.active_previews == 0 {
                state.resume_at = Some(Instant::now() + BACKGROUND_RESUME_COOLDOWN);
            }
        });
    }
}

/// Waits for all preview guards and the cooldown. Call immediately before
/// dispatching a background stage; preview code must never reach this gate.
async fn wait_for_background_resume() {
    let mut state_rx = BACKGROUND_PAUSE.subscribe();

    loop {
        // Mark this version seen so a subsequent change cannot be missed.
        let state = *state_rx.borrow_and_update();
        if state.active_previews > 0 {
            if state_rx.changed().await.is_err() {
                return; // The static sender cannot close.
            }
            continue;
        }

        let Some(resume_at) = state.resume_at else {
            return;
        };
        let cooldown = resume_at.saturating_duration_since(Instant::now());
        if cooldown.is_zero() {
            return;
        }

        // Restart the loop if another preview begins during the cooldown.
        tokio::select! {
            _ = tokio::time::sleep(cooldown) => {}
            _ = state_rx.changed() => {}
        }
    }
}

/// Runs a blocking background stage after the preview gate opens. Acquire any
/// concurrency permit first so permit waiters observe newer pauses.
///
/// The job itself is profiled by the caller on the blocking-pool thread. Tracy
/// zones deliberately do not span the asynchronous pause or thread handoff.
pub async fn run_background_blocking<F, R>(job: F) -> Result<R, tokio::task::JoinError>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    wait_for_background_resume().await;
    tokio::task::spawn_blocking(job).await
}

/// Runs one thumbnail generation job while enforcing the process-wide CPU
/// budget. Acquire the permit before checking the preview pause so queued jobs
/// cannot all start together when the pause ends.
pub async fn run_thumbnail_blocking<F, R>(job: F) -> Result<R, tokio::task::JoinError>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let permit = THUMBNAIL_GENERATION_PERMITS
        .clone()
        .acquire_owned()
        .await
        .expect("the static thumbnail semaphore is never closed");
    run_background_blocking(move || {
        // The permit belongs to the blocking task so cancellation of its async
        // caller cannot release capacity while thumbnail generation continues.
        let _permit = permit;
        job()
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_team_reserves_ui_parallelism_adaptively() {
        for (available, expected) in [
            (1, 1),
            (2, 1),
            (3, 2),
            (4, 3),
            (5, 3),
            (6, 4),
            (8, 6),
            (32, 30),
        ] {
            assert_eq!(raw_preview_threads_for(available), expected);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn resumes_only_after_the_last_preview_plus_cooldown() {
        let first = pause_background_work();
        let second = pause_background_work();

        drop(first);
        assert!(
            tokio::time::timeout(BACKGROUND_RESUME_COOLDOWN * 4, wait_for_background_resume(),)
                .await
                .is_err()
        );

        drop(second);
        assert!(
            tokio::time::timeout(BACKGROUND_RESUME_COOLDOWN / 2, wait_for_background_resume(),)
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(BACKGROUND_RESUME_COOLDOWN * 2, wait_for_background_resume(),)
                .await
                .is_ok()
        );
    }
}
