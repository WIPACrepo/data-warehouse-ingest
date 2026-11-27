use crate::error::AppError;

#[test]
fn test_app_error_debug() {
    // Test that AppError implements Debug
    fn assert_debug<T: std::fmt::Debug>() {}
    assert_debug::<AppError>();
}

/// Server errors never return their internal detail (database or
/// Kubernetes errors, setting names): only the error code and a reference
/// to the log line. Client errors keep their message.
#[tokio::test]
async fn test_server_error_detail_is_not_returned() {
    use crate::error::AppError;
    use axum::response::IntoResponse;
    async fn body(e: AppError) -> (u16, serde_json::Value) {
        let resp = e.into_response();
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
    let secret = "mongodb://user:pw@db:27017 timed out";
    let (status, json) = body(AppError::DatabaseError(secret.into())).await;
    assert_eq!(status, 500);
    assert_eq!(json["error"], "database_error");
    let msg = json["message"].as_str().unwrap();
    assert!(
        msg.contains("reference") && !msg.contains("mongodb"),
        "{msg}"
    );

    let (status, json) = body(AppError::ValidationError("bad limit".into())).await;
    assert_eq!(status, 400);
    assert_eq!(json["message"], "bad limit");
}
