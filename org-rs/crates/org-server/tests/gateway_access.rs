//! Check the public router, including rejection before reading an untrusted body.
use axum::body::Body;
use http::{Request, StatusCode};
use org_core::{create_test_user_and_token, now_ms, sha256_hex, AppState, Role};
use org_server::build_app;
use tower::ServiceExt;

#[tokio::test]
async fn all_gateway_routes_require_one_current_member_credential() {
    let state = AppState::new_in_memory("gateway").unwrap();
    let (_, guest) = create_test_user_and_token(
        &state,
        "guest@example.invalid",
        "Guest",
        Role::ExternalGuest,
        &[],
        &[],
    )
    .unwrap();
    let (id, member) = create_test_user_and_token(
        &state,
        "member@example.invalid",
        "Member",
        Role::Member,
        &[],
        &[],
    )
    .unwrap();
    state
        .db
        .write(|conn| {
            conn.execute(
                "INSERT INTO runners (id, name, enrollment_token_hash, enrolled, created_at)
                 VALUES ('r1','runner','unused',1,0)",
                [],
            )?;
            conn.execute(
                "INSERT INTO tokens (token_hash, kind, host_id, expires_at, created_at)
                 VALUES (?1,'runner','r1',?2,0)",
                rusqlite::params![sha256_hex(b"synthetic-runner"), now_ms() + 60_000],
            )?;
            conn.execute("UPDATE users SET active=0 WHERE id=?1", [&id])?;
            Ok(())
        })
        .unwrap();

    let app = build_app(state);
    for path in [
        "/v1/audio/transcriptions",
        "/v1/audio/speech",
        "/v1/chat/completions",
    ] {
        for (credentials, expected) in [
            (vec![], StatusCode::UNAUTHORIZED),
            (vec!["bogus"], StatusCode::UNAUTHORIZED),
            (vec![&member, &guest], StatusCode::UNAUTHORIZED),
            (vec![&member], StatusCode::UNAUTHORIZED),
            (vec![&guest], StatusCode::FORBIDDEN),
            (vec!["synthetic-runner"], StatusCode::FORBIDDEN),
        ] {
            let mut request = Request::post(path).header("X-Pod-User", &id);
            for token in credentials {
                request = request.header("authorization", format!("Bearer {token}"));
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{path}");
            assert_eq!(response.headers()["cache-control"], "no-store");
        }
    }
}
