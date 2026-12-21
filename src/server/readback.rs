//! Reads back what lights show after a change.
//!
//! The bridge acknowledges a change before the lights have followed, so an
//! immediate read can return the previous state or one halfway through a fade.

use std::{future::Future, time::Duration};

use tokio::time::{Instant, sleep, timeout};

use super::lights::Settings;
use crate::hue::{HueError, lights::Light};

/// Transition the bridge applies when none is given.
const DEFAULT_TRANSITION: Duration = Duration::from_millis(400);
/// Longest wait for the lights to settle: the caller is waiting for the answer.
const MAX_WAIT: Duration = Duration::from_secs(2);
const READ_INTERVAL: Duration = Duration::from_millis(200);
/// Limit for one read, so that a bridge going silent does not hold the answer.
const READ_TIMEOUT: Duration = Duration::from_secs(1);
/// The bridge stores brightness in steps of about 0.4 %.
const BRIGHTNESS_STEP: f64 = 0.5;

/// What was read after a change.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ReadBack<T> {
    /// The last state read, if any read succeeded.
    pub state: Option<T>,
    /// Whether `state` was read twice in a row once the transition was over, and
    /// matches the request.
    pub settled: bool,
}

/// Waits for the transition, then calls `read` until it returns the same matching
/// state twice in a row, or time runs out. Never fails: the change itself has
/// already been accepted.
pub(super) async fn read_back<T, F, Fut>(
    transition_ms: Option<u32>,
    read: F,
    matches: impl Fn(&T) -> bool,
) -> ReadBack<T>
where
    T: PartialEq,
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T, HueError>>,
{
    let deadline = Instant::now() + MAX_WAIT;
    let transition = transition_ms.map_or(DEFAULT_TRANSITION, |ms| {
        Duration::from_millis(u64::from(ms))
    });
    sleep(transition.min(MAX_WAIT)).await;

    let mut last: Option<T> = None;
    loop {
        match timeout(READ_TIMEOUT, read()).await {
            Ok(Ok(state)) => {
                if transition <= MAX_WAIT && matches(&state) && last.as_ref() == Some(&state) {
                    return ReadBack {
                        state: Some(state),
                        settled: true,
                    };
                }
                last = Some(state);
            }
            Ok(Err(err)) => tracing::debug!("cannot read the state after a change: {err}"),
            Err(_) => tracing::debug!("reading the state after a change took too long"),
        }
        if Instant::now() + READ_INTERVAL > deadline {
            return ReadBack {
                state: last,
                settled: false,
            };
        }
        sleep(READ_INTERVAL).await;
    }
}

/// Whether `light` is on or off as asked, at the brightness asked if it can dim.
/// Colours are not compared: a light replaces one it cannot show by the nearest.
pub(super) fn follows(light: &Light, settings: &Settings) -> bool {
    let on = settings.switched_on();
    if on.is_some_and(|on| on != light.on.on) {
        return false;
    }
    match (settings.brightness, light.dimming) {
        (Some(wanted), Some(dimming)) if light.on.on => {
            (dimming.brightness - wanted).abs() <= BRIGHTNESS_STEP
        }
        _ => true,
    }
}
