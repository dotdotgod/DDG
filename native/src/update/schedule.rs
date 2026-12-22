use super::{
    UpdateHost, UpdateState, apply, controller,
    model::{Change, UpdatePhase, UpdateResult},
};
use crate::widgets::action_button;
use gpui::{Context, Div, div, prelude::*};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Notify;

#[derive(Default)]
pub(super) struct Schedule {
    pub(super) checked: Option<Instant>,
    pub(super) prepared: Option<apply::Prepared>,
    pub(super) on_quit: bool,
    pub(super) failure: Option<String>,
    wake: Arc<Notify>,
}

impl Schedule {
    pub(super) fn wake(&self) {
        self.wake.notify_one();
    }
}

impl UpdateState {
    fn next_check_in(&self, now: Instant) -> Option<Duration> {
        self.controller.auto_check().then(|| {
            self.schedule.checked.map_or(Duration::ZERO, |last| {
                let interval = Duration::from_secs(self.controller.config.check_interval_secs);
                (last + interval).saturating_duration_since(now)
            })
        })
    }

    fn wake_if_check_became_eligible(
        &self,
        was_eligible: &mut bool,
        now: Instant,
        confirming: bool,
    ) {
        let eligible = !confirming
            && !self.schedule.on_quit
            && self.controller.can_check(true)
            && self.controller.paths.is_ok()
            && self.next_check_in(now) == Some(Duration::ZERO);
        if !std::mem::replace(was_eligible, eligible) && eligible {
            self.schedule.wake();
        }
    }
}

pub(crate) fn start_timer<H: UpdateHost>(cx: &mut Context<H>) {
    cx.on_release(|host, _| host.update_state().schedule.wake())
        .detach();
    cx.spawn(async move |desktop, cx| {
        let Ok(wake) = desktop.update(cx, |host, _| host.update_state().schedule.wake.clone())
        else {
            return;
        };
        while let Ok((delay, _retry)) = desktop.update(cx, |host, cx| {
            let state = host.update_state();
            let delay = state.next_check_in(Instant::now());
            if delay != Some(Duration::ZERO) {
                return (delay, None);
            }

            let checked = state.schedule.checked;
            let had_error = matches!(state.controller.phase, UpdatePhase::Error(_));
            if !host
                .any_update_modal_mut()
                .is_some_and(|m| m.has_confirmation())
            {
                controller::check_updates(host, true);
                let state = host.update_state();
                if state.schedule.checked != checked {
                    cx.notify();
                    return (state.next_check_in(Instant::now()), None);
                }
                if !had_error && matches!(state.controller.phase, UpdatePhase::Error(_)) {
                    cx.notify();
                }
            }

            // An overdue check can't run yet. Retry when the last blocker clears.
            let mut was_eligible = false;
            (
                None,
                Some(cx.observe_self(move |host, _| {
                    let confirming = host
                        .any_update_modal_mut()
                        .is_some_and(|m| m.has_confirmation());
                    host.update_state().wake_if_check_became_eligible(
                        &mut was_eligible,
                        Instant::now(),
                        confirming,
                    );
                })),
            )
        }) {
            if let Some(delay) = delay {
                tokio::select! {
                    biased;
                    _ = wake.notified() => {},
                    _ = async { cx.background_executor().timer(delay).await } => {},
                }
            } else {
                wake.notified().await;
            }
        }
    })
    .detach();
}

fn prepare<H: UpdateHost>(host: &mut H) {
    let state = host.update_state();
    let UpdatePhase::UpdateAvailable(release) = &state.controller.phase else {
        return;
    };
    let Ok(paths) = state.controller.paths.clone() else {
        return;
    };
    if state.controller.active_req_id.is_some() {
        return;
    }
    let tag = release.tag.clone();
    let repo = release.repo.clone();
    let id = host.run_update(move || async move {
        UpdateResult::Prepared(apply::prepare(paths, tag, Some(repo)).await)
    });
    let state = host.update_state_mut();
    state.controller.active_req_id = Some(id);
    state.schedule.failure = None;
}

pub(crate) fn apply_on_quit<H: UpdateHost>(host: &mut H) -> bool {
    let state = host.update_state();
    let UpdatePhase::UpdateAvailable(release) = &state.controller.phase else {
        return false;
    };
    if !state.schedule.on_quit
        || state.schedule.prepared.is_none()
        || state.controller.active_req_id.is_some()
    {
        return false;
    }
    let change = Change::LocalApply {
        tag: release.tag.clone(),
        repo: Some(release.repo.clone()),
    };
    controller::run_change(host, change, super::model::ApplyPolicy::ON_QUIT);
    host.update_state_mut().controller.request_quit()
}

pub(super) fn controls<H: UpdateHost>(host: &H, cx: &mut Context<H>) -> Div {
    let state = host.update_state();
    let row = div().flex().flex_wrap().items_center().gap_2().text_xs();
    if !cfg!(target_os = "macos")
        || !matches!(state.controller.phase, UpdatePhase::UpdateAvailable(_))
        || !std::env::current_exe().is_ok_and(|p| controller::enclosing_app(&p).is_some())
    {
        return row;
    }
    if state.controller.active_req_id.is_some() {
        return row.child(if state.schedule.prepared.is_some() {
            "Checking for updates…"
        } else {
            "Downloading and verifying…"
        });
    }
    if state.schedule.prepared.is_none() {
        return row
            .children(state.schedule.failure.clone())
            .child(action_button(
                cx,
                "update-prepare",
                "Download in Background",
                |host, _, cx| {
                    prepare(host);
                    cx.notify();
                },
            ));
    }
    let scheduled = state.schedule.on_quit;
    row.child(if scheduled {
        "Ready · Installs on Quit without stopping sessions"
    } else {
        "Download verified"
    })
    .child(action_button(
        cx,
        "update-on-quit",
        if scheduled {
            "Cancel Install on Quit"
        } else {
            "Install on Quit"
        },
        move |host: &mut H, _, cx| {
            let state = host.update_state_mut();
            state.schedule.on_quit = !scheduled && state.schedule.prepared.is_some();
            cx.notify();
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddg_agents_update::{config::AutoCheckPolicy, manager::UpdatePaths};
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    #[test]
    fn deadline_tracks_last_check_and_current_interval() {
        let mut state = UpdateState::default();
        let start = Instant::now();
        assert_eq!(state.next_check_in(start), Some(Duration::ZERO));

        state.schedule.checked = Some(start);
        state.controller.config.check_interval_secs = 900;
        let due = start + Duration::from_secs(900);
        assert_eq!(
            state.next_check_in(due - Duration::from_secs(1)),
            Some(Duration::from_secs(1))
        );
        assert_eq!(state.next_check_in(due), Some(Duration::ZERO));
        assert_eq!(
            state.next_check_in(due + Duration::from_secs(1)),
            Some(Duration::ZERO)
        );

        state.controller.config.check_interval_secs = 1800;
        assert_eq!(state.next_check_in(due), Some(Duration::from_secs(900)));
        state.controller.config.auto_check = AutoCheckPolicy::Off;
        assert_eq!(state.next_check_in(due), None);
        state.controller.config.auto_check = AutoCheckPolicy::On;
        assert_eq!(state.next_check_in(due), Some(Duration::from_secs(900)));
    }

    #[test]
    fn overdue_check_wakes_only_when_the_last_blocker_clears() {
        let mut state = UpdateState::default();
        state.controller.paths = Ok(UpdatePaths {
            config_dir: Default::default(),
            state_dir: Default::default(),
            dist_dir: Default::default(),
        });
        let now = Instant::now();
        let mut was_eligible = false;
        let mut cx = Context::from_waker(Waker::noop());
        let mut observe = |state: &UpdateState, confirming| {
            state.wake_if_check_became_eligible(&mut was_eligible, now, confirming);
            pin!(state.schedule.wake.notified()).poll(&mut cx)
        };

        assert_eq!(observe(&state, true), Poll::Pending);
        state.schedule.on_quit = true;
        assert_eq!(observe(&state, false), Poll::Pending);
        state.schedule.on_quit = false;
        state.controller.active_req_id = Some(1);
        assert_eq!(observe(&state, false), Poll::Pending);
        state.controller.active_req_id = None;
        assert_eq!(observe(&state, false), Poll::Ready(()));
        assert_eq!(observe(&state, false), Poll::Pending);
    }

    #[test]
    fn wake_is_retained_until_the_timer_waits() {
        let schedule = Schedule::default();
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(pin!(schedule.wake.notified()).poll(&mut cx), Poll::Pending);
        schedule.wake();
        assert_eq!(
            pin!(schedule.wake.notified()).poll(&mut cx),
            Poll::Ready(())
        );
        assert_eq!(pin!(schedule.wake.notified()).poll(&mut cx), Poll::Pending);
    }
}
