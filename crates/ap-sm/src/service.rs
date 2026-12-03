//! State management as a SOME/IP service (the `UpdateRequest` and `TriggerIn` interfaces).

use std::sync::{Arc, Mutex, PoisonError};

use ap_com::message::ReturnCode;
use ap_core::AutosarError;

use crate::{SmError, StateControl, StateManager};

ap_com::service! {
    /// State management operations offered to Update and Configuration Management and tools.
    pub mod sm_service {
        id = 0x0510, major = 1;
        methods {
            /// Starts an update session.
            1 => fn request_update_session() -> ();
            /// Switches the listed function groups off for updating.
            2 => fn prepare_update(groups: Vec<String>) -> ();
            /// Starts the updated groups again for verification.
            3 => fn verify_update(groups: Vec<String>) -> ();
            /// Switches the groups off before a rollback.
            4 => fn prepare_rollback(groups: Vec<String>) -> ();
            /// Ends the session and restores the previous modes.
            5 => fn stop_update_session() -> ();
            /// Restarts the machine.
            6 => fn reset_machine() -> ();
            /// Requests a mode for a function group.
            7 => fn set_state(group: String, mode: String) -> ();
            /// Reads the mode of a function group.
            8 => fn get_state(group: String) -> String;
            /// Platform health management reports that `supervision` of a process in `group`
            /// expired; returns what recovery did.
            9 => fn supervision_expired(supervision: String, group: String) -> String;
        }
        events {}
    }
}

/// Maps a state management error to the return code of an error response.
#[must_use]
pub fn return_code(e: &SmError) -> ReturnCode {
    // AUTOSAR application errors start at 0x20.
    ReturnCode::Other(0x20 + u8::try_from(e.value()).unwrap_or(0))
}

/// Serves a shared [`StateManager`] through the generated skeleton.
pub struct SmProvider<C: StateControl + 'static>(pub Arc<Mutex<StateManager<C>>>);

impl<C: StateControl + 'static> SmProvider<C> {
    fn with<T>(
        &self,
        f: impl FnOnce(&mut StateManager<C>) -> Result<T, SmError>,
    ) -> Result<T, ReturnCode> {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner)).map_err(|e| return_code(&e))
    }
}

impl<C: StateControl + 'static> sm_service::Service for SmProvider<C> {
    fn request_update_session(&mut self) -> Result<(), ReturnCode> {
        self.with(StateManager::request_update_session)
    }
    fn prepare_update(&mut self, groups: Vec<String>) -> Result<(), ReturnCode> {
        self.with(|sm| sm.prepare_update(&groups))
    }
    fn verify_update(&mut self, groups: Vec<String>) -> Result<(), ReturnCode> {
        self.with(|sm| sm.verify_update(&groups))
    }
    fn prepare_rollback(&mut self, groups: Vec<String>) -> Result<(), ReturnCode> {
        self.with(|sm| sm.prepare_rollback(&groups))
    }
    fn stop_update_session(&mut self) -> Result<(), ReturnCode> {
        self.with(StateManager::stop_update_session)
    }
    fn reset_machine(&mut self) -> Result<(), ReturnCode> {
        self.with(StateManager::reset_machine)
    }
    fn set_state(&mut self, group: String, mode: String) -> Result<(), ReturnCode> {
        self.with(|sm| sm.request(&group, &mode))
    }
    fn get_state(&mut self, group: String) -> Result<String, ReturnCode> {
        self.with(|sm| sm.state(&group))
    }
    fn supervision_expired(
        &mut self,
        supervision: String,
        group: String,
    ) -> Result<String, ReturnCode> {
        self.with(|sm| {
            sm.map_supervision(&supervision, &group);
            Ok(sm.on_supervision_expired(&supervision).to_string())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ap_com::ComError;
    use ap_core::ManualClock;

    use super::*;
    use crate::RecoveryPolicy;

    struct Em(BTreeMap<String, String>);
    impl StateControl for Em {
        fn set_state(&mut self, fg: &str, mode: &str) -> Result<(), String> {
            self.0.insert(fg.into(), mode.into());
            Ok(())
        }
        fn get_state(&mut self, fg: &str) -> Result<String, String> {
            self.0.get(fg).cloned().ok_or_else(|| "unknown".into())
        }
    }

    #[test]
    fn update_flow_over_someip() {
        let sm = StateManager::new(
            Em(BTreeMap::new()),
            Arc::new(ManualClock::new()),
            RecoveryPolicy::default(),
        );
        let skeleton =
            sm_service::Skeleton::offer_tcp("127.0.0.1:0", SmProvider(Arc::new(Mutex::new(sm))))
                .unwrap();
        let proxy = sm_service::Proxy::connect(skeleton.local_addr()).unwrap();
        proxy.set_state("FG_1".into(), "on".into()).unwrap();
        assert_eq!(proxy.get_state("FG_1".into()).unwrap(), "on");
        proxy.request_update_session().unwrap();
        assert_eq!(
            proxy.request_update_session(),
            Err(ComError::Remote(return_code(&SmError::Busy)))
        );
        proxy.prepare_update(vec!["FG_1".into()]).unwrap();
        assert_eq!(proxy.get_state("FG_1".into()).unwrap(), "off");
        proxy.stop_update_session().unwrap();
        assert_eq!(proxy.get_state("FG_1".into()).unwrap(), "on");
        assert_eq!(
            proxy
                .supervision_expired("worker_alive".into(), "FG_1".into())
                .unwrap(),
            "recovered FG_1: restart the function group"
        );
    }
}
