use super::{AppRuntime, ForegroundObservation, ForegroundWindowToken};

#[derive(Default)]
pub(super) struct ForegroundSnapshot {
    target: Option<ForegroundWindowToken>,
    app: Option<String>,
    generation: u64,
}

impl ForegroundSnapshot {
    /// Invalidate the old app before querying a different window outside the lock.
    pub(super) fn begin(&mut self, target: Option<ForegroundWindowToken>) -> Option<u64> {
        if !super::should_refresh_foreground_app_metadata(self.target, target, self.app.is_some()) {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        self.target = target;
        self.app = None;
        Some(self.generation)
    }

    fn finish(&mut self, generation: u64, app: Option<String>) -> bool {
        if self.generation != generation {
            return false;
        }
        self.app = app.filter(|name| !name.trim().is_empty());
        true
    }
}

impl AppRuntime {
    pub fn remember_foreground_window(&self) {
        let observed = self.platform.window_focus.observe_foreground();
        self.remember_observation(observed);
    }

    pub(super) fn remember_observation(&self, observed: ForegroundObservation) {
        let target = match observed {
            ForegroundObservation::Own => return,
            ForegroundObservation::External(token) => Some(token),
            ForegroundObservation::Unavailable => None,
        };
        let Some(generation) = self
            .foreground
            .lock()
            .ok()
            .and_then(|mut state| state.begin(target))
        else {
            return;
        };
        let app = self.platform.window_focus.observed_app_name(observed);
        if let Ok(mut state) = self.foreground.lock()
            && state.finish(generation, app)
        {
            let _ = self.engine.set_active_app(state.app.clone());
        }
    }

    pub fn last_foreground_app_name(&self) -> Option<String> {
        self.foreground
            .lock()
            .ok()
            .and_then(|state| state.app.clone())
    }

    pub fn current_foreground_target(&self) -> Option<ForegroundWindowToken> {
        self.foreground.lock().ok().and_then(|state| state.target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_lookup_for_a_new_target_never_inherits_the_previous_app() {
        let mut state = ForegroundSnapshot::default();
        let a = Some(ForegroundWindowToken(10));
        let b = Some(ForegroundWindowToken(20));
        let first = state.begin(a).expect("initial lookup");
        assert!(state.finish(first, Some("Editor".into())));
        assert_eq!(state.begin(a), None);
        let second = state.begin(b).expect("target changed");
        assert_eq!(state.target, b);
        assert_eq!(state.app, None);
        assert!(state.finish(second, Some("  ".into())));
        assert_eq!(state.app, None);
        let retry = state.begin(b).expect("retry failed lookup");
        assert!(state.finish(retry, Some("Browser".into())));
        assert_eq!(state.app.as_deref(), Some("Browser"));
        let missing = state.begin(None).expect("target unavailable");
        assert!(state.finish(missing, None));
        assert_eq!(state.target, None);
        assert_eq!(state.app, None);
    }

    #[test]
    fn late_app_lookup_cannot_overwrite_a_revisited_target() {
        let mut state = ForegroundSnapshot::default();
        let target = Some(ForegroundWindowToken(10));
        let first = state.begin(target).expect("initial lookup");
        let middle = state
            .begin(Some(ForegroundWindowToken(20)))
            .expect("switch");
        let latest = state.begin(target).expect("return");
        assert!(state.finish(latest, Some("New".into())));
        assert!(!state.finish(middle, None));
        assert!(!state.finish(first, Some("Old".into())));
        assert_eq!(state.app.as_deref(), Some("New"));
    }
}
