//! Shared session stop logic.

use crate::session::Instance;
use serde::{Deserialize, Serialize};

/// Why a Session was stopped. Presentation metadata on `Instance::stop_cause`;
/// see `instance/flags.rs` for the authoritative boundary against
/// `idle_dormant_since`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopCause {
    /// The user stopped the Session (TUI/Web/CLI Stop).
    User,
    /// The Session was auto-stopped after an idle timeout.
    IdleTimeout,
}

impl StopCause {
    /// Wire spelling for `SessionResponse.stop_cause` and the persisted field.
    pub fn wire_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::IdleTimeout => "idle_timeout",
        }
    }

    /// Parse the wire spelling carried by `SessionResponse.stop_cause`.
    pub fn parse_wire(value: &str) -> Option<Self> {
        match value {
            "user" => Some(Self::User),
            "idle_timeout" => Some(Self::IdleTimeout),
            _ => None,
        }
    }

    /// User-facing description for tooltips and info panels.
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "Stopped manually",
            Self::IdleTimeout => "Stopped after idle timeout",
        }
    }
}

pub struct StopRequest {
    pub session_id: String,
    pub instance: Instance,
    pub cause: StopCause,
}

#[derive(Debug)]
pub struct StopResult {
    pub session_id: String,
    pub success: bool,
    pub error: Option<String>,
}

pub fn perform_stop(request: &StopRequest) -> StopResult {
    match request.instance.stop(request.cause) {
        Ok(()) => {
            crate::tmux::refresh_session_cache();
            StopResult {
                session_id: request.session_id.clone(),
                success: true,
                error: None,
            }
        }
        Err(e) => {
            tracing::error!(target: "session.stop", session_id = %request.session_id, error = %e, "perform_stop failed");
            StopResult {
                session_id: request.session_id.clone(),
                success: false,
                error: Some(e.to_string()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::instance::LifecycleOperation;

    fn create_test_instance() -> Instance {
        Instance::new("Test Session", "/tmp/test-project")
    }

    #[test]
    fn stop_cause_wire_spelling_matches_serde_and_labels() {
        for (cause, wire, label) in [
            (StopCause::User, "user", "Stopped manually"),
            (
                StopCause::IdleTimeout,
                "idle_timeout",
                "Stopped after idle timeout",
            ),
        ] {
            assert_eq!(cause.wire_str(), wire);
            assert_eq!(StopCause::parse_wire(wire), Some(cause));
            assert_eq!(cause.label(), label);
            assert_eq!(
                serde_json::to_string(&cause).unwrap(),
                format!("\"{wire}\"")
            );
            assert_eq!(
                serde_json::from_str::<StopCause>(&format!("\"{wire}\"")).unwrap(),
                cause
            );
        }
        assert_eq!(StopCause::parse_wire("unknown"), None);
    }

    #[test]
    fn finish_lifecycle_status_with_cause_records_only_stopped() {
        let mut inst = create_test_instance();
        let gen = inst
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Stop,
                crate::time::Duration::seconds(30),
                crate::time::Timestamp::now(),
            )
            .unwrap();
        assert!(inst.finish_lifecycle_status_with_cause(
            LifecycleOperation::Stop,
            gen,
            crate::session::Status::Stopped,
            Some(StopCause::User),
        ));
        assert_eq!(inst.status, crate::session::Status::Stopped);
        assert_eq!(inst.stop_cause, Some(StopCause::User));

        // A stale generation cannot overwrite the recorded cause.
        assert!(!inst.finish_lifecycle_status_with_cause(
            LifecycleOperation::Stop,
            gen,
            crate::session::Status::Error,
            None,
        ));
        assert_eq!(inst.stop_cause, Some(StopCause::User));

        // A failed stop commits Error without a cause.
        let gen = inst
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Stop,
                crate::time::Duration::seconds(30),
                crate::time::Timestamp::now(),
            )
            .unwrap();
        assert!(inst.finish_lifecycle_status_with_cause(
            LifecycleOperation::Stop,
            gen,
            crate::session::Status::Error,
            None,
        ));
        assert_eq!(inst.stop_cause, None);

        // A Stopped commit with no cause also clears a stale one.
        inst.stop_cause = Some(StopCause::IdleTimeout);
        let gen = inst
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Stop,
                crate::time::Duration::seconds(30),
                crate::time::Timestamp::now(),
            )
            .unwrap();
        assert!(inst.finish_lifecycle_status_with_cause(
            LifecycleOperation::Stop,
            gen,
            crate::session::Status::Stopped,
            None,
        ));
        assert_eq!(inst.stop_cause, None);
    }

    #[test]
    #[serial_test::serial]
    fn commit_helpers_write_and_clear_stop_cause_atomically() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let profile = "stop-cause-commit";
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        let mut instance = create_test_instance();
        instance.source_profile = profile.to_string();
        instance.status = crate::session::Status::Running;
        instance.stop_cause = Some(StopCause::IdleTimeout);
        let id = instance.id.clone();
        storage
            .update(|instances, _groups| {
                instances.push(instance.clone());
                Ok(())
            })
            .unwrap();
        instance
            .acquire_lifecycle_reservation(
                &storage,
                LifecycleOperation::Stop,
                Some(crate::session::Status::Stopped),
            )
            .unwrap();
        let gen = instance.lifecycle_generation;
        instance
            .commit_lifecycle_status_with_cause(
                &storage,
                LifecycleOperation::Stop,
                gen,
                crate::session::Status::Stopped,
                Some(StopCause::User),
            )
            .unwrap();
        let row = &storage.load().unwrap()[0];
        assert_eq!(row.id, id);
        assert_eq!(row.status, crate::session::Status::Stopped);
        assert_eq!(row.stop_cause, Some(StopCause::User));
        assert_eq!(instance.stop_cause, Some(StopCause::User));

        // A later failed stop commits Error and drops the old cause in the same write.
        instance
            .acquire_lifecycle_reservation(
                &storage,
                LifecycleOperation::Stop,
                Some(crate::session::Status::Stopped),
            )
            .unwrap();
        let gen = instance.lifecycle_generation;
        instance
            .commit_lifecycle_status_with_cause(
                &storage,
                LifecycleOperation::Stop,
                gen,
                crate::session::Status::Error,
                Some(StopCause::User),
            )
            .unwrap();
        let row = &storage.load().unwrap()[0];
        assert_eq!(row.status, crate::session::Status::Error);
        assert_eq!(row.stop_cause, None);
        assert_eq!(instance.stop_cause, None);

        // Launching clears a persisted cause in both the row and the working copy.
        storage
            .update(|instances, _groups| {
                instances[0].stop_cause = Some(StopCause::IdleTimeout);
                Ok(())
            })
            .unwrap();
        instance.stop_cause = Some(StopCause::IdleTimeout);
        instance.status = crate::session::Status::Starting;
        let gen = instance
            .acquire_lifecycle_reservation(&storage, LifecycleOperation::Launch, None)
            .unwrap();
        instance
            .commit_lifecycle_launch(&storage, gen, false, None)
            .unwrap();
        let row = &storage.load().unwrap()[0];
        assert_eq!(row.stop_cause, None);
        assert_eq!(instance.stop_cause, None);
    }

    #[test]
    #[serial_test::serial]
    fn test_stop_result_success_for_persisted_session_without_tmux_or_sandbox() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let profile = "stop-result-success";
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        let mut instance = create_test_instance();
        instance.source_profile = profile.to_string();
        let id = instance.id.clone();
        storage
            .update(|instances, _groups| {
                instances.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let request = StopRequest {
            session_id: id.clone(),
            instance,
            cause: StopCause::IdleTimeout,
        };

        let result = perform_stop(&request);

        assert!(result.success);
        assert!(result.error.is_none());
        assert_eq!(result.session_id, id);
        let row = &storage.load().unwrap()[0];
        assert_eq!(row.status, crate::session::Status::Stopped);
        assert_eq!(row.stop_cause, Some(StopCause::IdleTimeout));
    }
}
