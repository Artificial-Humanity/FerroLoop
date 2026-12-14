//! Native Antigravity language-server request syntax and loopback transport.

use std::borrow::Cow;

pub mod control;
pub mod transport;

/// ConnectRPC service for Antigravity language-server procedures.
pub const LANGUAGE_SERVER_SERVICE: &str = "/exa.language_server_pb.LanguageServerService";

/// Read-only requests for model configuration or conversation evidence.
pub enum ModelObservationRequest<'a> {
    Config,
    Trajectory {
        conversation_id: &'a str,
    },
    TrajectorySteps {
        conversation_id: &'a str,
        step_offset: u64,
    },
}

impl ModelObservationRequest<'_> {
    /// Return the native procedure name and its serialized JSON request body.
    pub fn request(self) -> (&'static str, Cow<'static, str>) {
        match self {
            Self::Config => ("GetCascadeModelConfigData", Cow::Borrowed("{}")),
            Self::Trajectory { conversation_id } => (
                "GetCascadeTrajectory",
                serde_json::json!({ "cascadeId": conversation_id })
                    .to_string()
                    .into(),
            ),
            Self::TrajectorySteps {
                conversation_id,
                step_offset,
            } => (
                "GetCascadeTrajectorySteps",
                serde_json::json!({ "cascadeId": conversation_id, "stepOffset": step_offset })
                    .to_string()
                    .into(),
            ),
        }
    }
}

/// Return the ConnectRPC path for a language-server method.
pub fn language_server_procedure(method: &str) -> String {
    format!("{LANGUAGE_SERVER_SERVICE}/{method}")
}

/// The model placeholder used for the first revert attempt.
pub const REVERT_FALLBACK_MODEL: &str = "MODEL_PLACEHOLDER_M418";

/// Native requests that change the state of a cascade.
pub enum CascadeControlRequest<'a> {
    RevertToStart {
        conversation_id: &'a str,
        plan_model: &'a str,
    },
    Cancel {
        conversation_id: &'a str,
    },
    DeleteTrajectory {
        conversation_id: &'a str,
    },
}

impl CascadeControlRequest<'_> {
    /// Return the full native procedure path and its serialized JSON request body.
    pub fn request(self) -> (String, String) {
        let (method, body) = match self {
            Self::RevertToStart {
                conversation_id,
                plan_model,
            } => (
                "RevertToCascadeStep",
                serde_json::json!({
                    "cascadeId": conversation_id,
                    "stepIndex": 0,
                    "conversationOnly": true,
                    "overrideConfig": {
                        "plannerConfig": {
                            "planModel": plan_model,
                            "requestedModel": {
                                "model": plan_model,
                            },
                        },
                    },
                }),
            ),
            Self::Cancel { conversation_id } => (
                "CancelCascadeInvocation",
                serde_json::json!({ "cascadeId": conversation_id }),
            ),
            Self::DeleteTrajectory { conversation_id } => (
                "DeleteCascadeTrajectory",
                serde_json::json!({ "cascadeId": conversation_id }),
            ),
        };
        (language_server_procedure(method), body.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cascade_controls_render_native_procedures_and_json() {
        let conversation_id = r#"cascade-"one""#;
        let cases = [
            (
                CascadeControlRequest::Cancel { conversation_id },
                "/exa.language_server_pb.LanguageServerService/CancelCascadeInvocation",
                r#"{"cascadeId":"cascade-\"one\""}"#,
            ),
            (
                CascadeControlRequest::DeleteTrajectory { conversation_id },
                "/exa.language_server_pb.LanguageServerService/DeleteCascadeTrajectory",
                r#"{"cascadeId":"cascade-\"one\""}"#,
            ),
            (
                CascadeControlRequest::RevertToStart {
                    conversation_id,
                    plan_model: "MODEL_PLACEHOLDER_M418",
                },
                "/exa.language_server_pb.LanguageServerService/RevertToCascadeStep",
                concat!(
                    r#"{"cascadeId":"cascade-\"one\"","conversationOnly":true,"overrideConfig":"#,
                    r#"{"plannerConfig":{"planModel":"MODEL_PLACEHOLDER_M418","requestedModel":"#,
                    r#"{"model":"MODEL_PLACEHOLDER_M418"}}},"stepIndex":0}"#,
                ),
            ),
        ];
        for (request, expected_path, expected_body) in cases {
            let (path, body) = request.request();
            assert_eq!(path, expected_path);
            assert_eq!(body, expected_body);
        }
    }
}
