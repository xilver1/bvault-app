//! The user's own view of their sessions: who am I, and which devices are in.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use bvault_meta::DeviceSession;

use crate::error::{ApiResult, GatewayError};
use crate::routes::AuthUser;
use crate::state::AppState;

#[derive(Serialize)]
pub struct Me {
    user_id: Uuid,
    username: String,
    session_id: Uuid,
    expires_at: DateTime<Utc>,
}

pub async fn me(user: AuthUser, State(st): State<AppState>) -> ApiResult<Json<Me>> {
    let session = user.session.ok_or(GatewayError::Unauthorized)?;
    let username = st
        .meta
        .username(user.id)
        .await?
        .ok_or(GatewayError::Unauthorized)?;
    Ok(Json(Me {
        user_id: user.id,
        username,
        session_id: session.id,
        expires_at: session.expires_at,
    }))
}

#[derive(Serialize)]
pub struct SessionInfo {
    #[serde(flatten)]
    session: DeviceSession,
    /// The one making this request.
    current: bool,
}

pub async fn list(user: AuthUser, State(st): State<AppState>) -> ApiResult<Json<Vec<SessionInfo>>> {
    let current = user.session.map(|s| s.id);
    let sessions = st.meta.list_sessions(user.id).await?;
    Ok(Json(
        sessions
            .into_iter()
            .map(|session| SessionInfo {
                current: Some(session.id) == current,
                session,
            })
            .collect(),
    ))
}

pub async fn revoke(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    if st.meta.revoke_session(user.id, id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(GatewayError::NotFound)
    }
}
