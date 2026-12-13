use axum::http::{Method, StatusCode};

use crate::source::{strip_prefix_path, RouteError};

pub fn resolve(path: &str, method: &Method) -> Result<String, RouteError> {
    let upstream_path = strip_prefix_path(path, "v1");
    if upstream_path.is_empty() {
        return Err(RouteError {
            status: StatusCode::NOT_FOUND,
            message: "v1 endpoint not found",
        });
    }

    if upstream_path == "models" {
        return if *method == Method::GET || *method == Method::HEAD {
            Ok("models".to_string())
        } else {
            Err(RouteError {
                status: StatusCode::METHOD_NOT_ALLOWED,
                message: "method not allowed for v1 endpoint",
            })
        };
    }
    if upstream_path.starts_with("models/") {
        return if *method == Method::GET || *method == Method::HEAD {
            Ok(upstream_path)
        } else {
            Err(RouteError {
                status: StatusCode::METHOD_NOT_ALLOWED,
                message: "method not allowed for v1 endpoint",
            })
        };
    }
    if upstream_path == "responses" || upstream_path == "responses/compact" {
        return if *method == Method::POST {
            Ok(upstream_path)
        } else {
            Err(RouteError {
                status: StatusCode::METHOD_NOT_ALLOWED,
                message: "method not allowed for v1 endpoint",
            })
        };
    }
    if upstream_path == "chat/completions" {
        return if *method == Method::POST {
            Ok(upstream_path)
        } else {
            Err(RouteError {
                status: StatusCode::METHOD_NOT_ALLOWED,
                message: "method not allowed for v1 endpoint",
            })
        };
    }
    if upstream_path.starts_with("responses/") {
        if *method == Method::GET || *method == Method::DELETE {
            return Err(RouteError {
                status: StatusCode::NOT_IMPLEMENTED,
                message: "response retrieval and deletion are unavailable because responses are not stored",
            });
        }
        return Err(RouteError {
            status: StatusCode::METHOD_NOT_ALLOWED,
            message: "method not allowed for v1 endpoint",
        });
    }
    if upstream_path == "images/generations" {
        return if *method == Method::POST {
            Ok(upstream_path)
        } else {
            Err(RouteError {
                status: StatusCode::METHOD_NOT_ALLOWED,
                message: "method not allowed for v1 endpoint",
            })
        };
    }
    if upstream_path == "videos/generations" {
        return if *method == Method::POST {
            Ok(upstream_path)
        } else {
            Err(RouteError {
                status: StatusCode::METHOD_NOT_ALLOWED,
                message: "method not allowed for v1 endpoint",
            })
        };
    }
    if matches!(
        upstream_path.as_str(),
        "audio/transcriptions" | "audio/speech"
    ) {
        return if *method == Method::POST {
            Ok(upstream_path)
        } else {
            Err(RouteError {
                status: StatusCode::METHOD_NOT_ALLOWED,
                message: "method not allowed for v1 audio endpoint",
            })
        };
    }
    if upstream_path == "realtime" {
        return if *method == Method::GET {
            Ok(upstream_path)
        } else {
            Err(RouteError {
                status: StatusCode::METHOD_NOT_ALLOWED,
                message: "method not allowed for v1 realtime endpoint",
            })
        };
    }
    if let Some(task_id) = upstream_path.strip_prefix("videos/") {
        if task_id.is_empty() || task_id.contains('/') {
            return Err(RouteError {
                status: StatusCode::NOT_FOUND,
                message: "v1 endpoint not found",
            });
        }
        return if *method == Method::GET {
            Ok(upstream_path)
        } else {
            Err(RouteError {
                status: StatusCode::METHOD_NOT_ALLOWED,
                message: "method not allowed for v1 video endpoint",
            })
        };
    }
    Err(RouteError {
        status: StatusCode::NOT_FOUND,
        message: "v1 endpoint not found",
    })
}

#[cfg(test)]
mod tests {
    use super::resolve;
    use axum::http::{Method, StatusCode};

    #[test]
    fn response_retrieval_and_deletion_are_rejected_without_provider_dispatch() {
        for method in [Method::GET, Method::DELETE] {
            let error = resolve("/v1/responses/resp_123", &method).unwrap_err();
            assert_eq!(error.status, StatusCode::NOT_IMPLEMENTED);
            assert!(error.message.contains("responses are not stored"));
        }
    }

    #[test]
    fn ac_001_resolves_audio_routes_and_realtime_upgrade_path() {
        assert_eq!(
            resolve("/v1/audio/transcriptions", &Method::POST).unwrap(),
            "audio/transcriptions"
        );
        assert_eq!(
            resolve("/v1/audio/speech", &Method::POST).unwrap(),
            "audio/speech"
        );
        assert_eq!(resolve("/v1/realtime", &Method::GET).unwrap(), "realtime");
        assert_eq!(
            resolve("/v1/audio/speech", &Method::GET)
                .unwrap_err()
                .status,
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            resolve("/v1/audio/transcriptions", &Method::GET)
                .unwrap_err()
                .status,
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            resolve("/v1/realtime", &Method::POST).unwrap_err().status,
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            resolve("/v1/audio/unknown", &Method::POST)
                .unwrap_err()
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            resolve("/v1/realtime/session", &Method::GET)
                .unwrap_err()
                .status,
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn ac_001_does_not_claim_the_shutdown_openai_videos_api() {
        assert_eq!(
            resolve("/v1/videos", &Method::POST).unwrap_err().status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            resolve("/v1/videos/video_123/content", &Method::GET)
                .unwrap_err()
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            resolve("/v1/videos/video_123/content", &Method::POST)
                .unwrap_err()
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            resolve("/v1/videos/video_123", &Method::POST)
                .unwrap_err()
                .status,
            StatusCode::METHOD_NOT_ALLOWED
        );
    }
}
