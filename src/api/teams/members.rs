//! Team member management handlers.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use std::sync::Arc;
use uuid::Uuid;

use crate::db::{
    actions, resource_types, TeamAuditAction, TeamAuditResourceType, TeamMemberWithUser,
    UpdateMemberRoleRequest, User,
};
use crate::AppState;

use super::super::audit::{audit_log, ClientIp};
use super::super::auth::{issue_password_reset_token, RESET_TOKEN_TTL_MINUTES};
use super::super::authz::is_privileged_user;
use super::super::error::ApiError;
use super::super::validation::validate_uuid;
use super::audit::log_team_audit;
use super::{can_manage_role, get_user_team_membership, require_team_ability, validate_role_value};
use crate::db::rbac::{role_is_owner, Ability};

/// A password reset link created by an instance admin.
#[derive(serde::Serialize)]
pub struct MemberPasswordResetResponse {
    /// Path and query of the reset page, relative to the dashboard's origin.
    pub reset_path: String,
    pub expires_at: String,
    /// Whether the link was also emailed to the member.
    pub email_sent: bool,
}

/// List team members
pub async fn list_members(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    user: User,
) -> Result<Json<Vec<TeamMemberWithUser>>, ApiError> {
    // Validate ID format
    if let Err(e) = validate_uuid(&id, "team_id") {
        return Err(ApiError::validation_field("team_id", e));
    }

    // Check user is a member of the team
    require_team_ability(&state.db, &id, &user.id, None).await?;

    let members = sqlx::query_as::<_, TeamMemberWithUser>(
        r#"
        SELECT tm.id, tm.team_id, tm.user_id, tm.role, tm.created_at,
               u.name as user_name, u.email as user_email
        FROM team_members tm
        INNER JOIN users u ON tm.user_id = u.id
        WHERE tm.team_id = ?
        ORDER BY
            CASE tm.role
                WHEN 'owner' THEN 1
                WHEN 'admin' THEN 2
                WHEN 'developer' THEN 3
                WHEN 'deployer' THEN 4
                WHEN 'viewer' THEN 6
                ELSE 5
            END,
            tm.created_at ASC
        "#,
    )
    .bind(&id)
    .fetch_all(&state.db)
    .await?;

    Ok(Json(members))
}

/// Invite/add a member to a team
pub async fn invite_member(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    user: User,
    Json(req): Json<crate::db::InviteMemberRequest>,
) -> Result<(StatusCode, Json<TeamMemberWithUser>), ApiError> {
    // Validate ID format
    if let Err(e) = validate_uuid(&id, "team_id") {
        return Err(ApiError::validation_field("team_id", e));
    }

    // Validate role (preset or custom role of this team)
    let target_role = validate_role_value(&state.db, &id, &req.role).await?;

    // Check user has permission to manage members
    let membership =
        require_team_ability(&state.db, &id, &user.id, Some(Ability::TeamManage)).await?;

    // Check user can assign the target role
    if !can_manage_role(&state.db, &id, &membership.role, &target_role).await? {
        return Err(ApiError::forbidden(
            "You don't have permission to assign this role",
        ));
    }

    // Find the user to invite (by email or ID)
    let target_user: Option<User> = if req.user_identifier.contains('@') {
        sqlx::query_as("SELECT * FROM users WHERE email = ?")
            .bind(&req.user_identifier)
            .fetch_optional(&state.db)
            .await?
    } else {
        sqlx::query_as("SELECT * FROM users WHERE id = ?")
            .bind(&req.user_identifier)
            .fetch_optional(&state.db)
            .await?
    };

    let target_user = target_user.ok_or_else(|| ApiError::not_found("User not found"))?;

    // Check if user is already a member
    let existing = get_user_team_membership(&state.db, &id, &target_user.id).await?;
    if existing.is_some() {
        return Err(ApiError::conflict("User is already a member of this team"));
    }

    // Add the member
    let member_id = Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();

    sqlx::query(
        r#"
        INSERT INTO team_members (id, team_id, user_id, role, created_at)
        VALUES (?, ?, ?, ?, ?)
        "#,
    )
    .bind(&member_id)
    .bind(&id)
    .bind(&target_user.id)
    .bind(&target_role)
    .bind(&now)
    .execute(&state.db)
    .await
    .map_err(|e| {
        tracing::error!("Failed to add team member: {}", e);
        ApiError::database("Failed to add team member")
    })?;

    let member = TeamMemberWithUser {
        id: member_id.clone(),
        team_id: id.clone(),
        user_id: target_user.id.clone(),
        role: target_role.clone(),
        created_at: now,
        user_name: target_user.name.clone(),
        user_email: target_user.email.clone(),
    };

    // Log audit event for member addition
    if let Err(e) = log_team_audit(
        &state.db,
        &id,
        Some(&user.id),
        TeamAuditAction::MemberJoined,
        TeamAuditResourceType::Member,
        Some(&target_user.id),
        Some(serde_json::json!({
            "email": &target_user.email,
            "name": &target_user.name,
            "role": &req.role,
            "added_by": &user.email
        })),
    )
    .await
    {
        tracing::error!("Failed to log member addition audit: {}", e);
    }

    tracing::info!("Added {} to team as {}", member.user_email, member.role);

    Ok((StatusCode::CREATED, Json(member)))
}

/// Update a member's role
pub async fn update_member_role(
    State(state): State<Arc<AppState>>,
    Path((team_id, user_id)): Path<(String, String)>,
    user: User,
    Json(req): Json<UpdateMemberRoleRequest>,
) -> Result<Json<TeamMemberWithUser>, ApiError> {
    // Validate IDs
    if let Err(e) = validate_uuid(&team_id, "team_id") {
        return Err(ApiError::validation_field("team_id", e));
    }
    if let Err(e) = validate_uuid(&user_id, "user_id") {
        return Err(ApiError::validation_field("user_id", e));
    }

    // Validate role (preset or custom role of this team)
    let new_role = validate_role_value(&state.db, &team_id, &req.role).await?;

    // Check user has permission to manage members
    let membership =
        require_team_ability(&state.db, &team_id, &user.id, Some(Ability::TeamManage)).await?;

    // Get the target member
    let target_membership = get_user_team_membership(&state.db, &team_id, &user_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Team member not found"))?;
    let target_current_role = target_membership.role.clone();

    // Check user can manage the target's current role
    if !can_manage_role(&state.db, &team_id, &membership.role, &target_current_role).await? {
        return Err(ApiError::forbidden(
            "You don't have permission to modify this member",
        ));
    }

    // Check user can assign the new role
    if !can_manage_role(&state.db, &team_id, &membership.role, &new_role).await? {
        return Err(ApiError::forbidden(
            "You don't have permission to assign this role",
        ));
    }

    // Cannot change the last owner's role
    if role_is_owner(&target_current_role) {
        let owner_count: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM team_members WHERE team_id = ? AND role = 'owner'",
        )
        .bind(&team_id)
        .fetch_one(&state.db)
        .await?;

        if owner_count.0 <= 1 && !role_is_owner(&new_role) {
            return Err(ApiError::bad_request(
                "Cannot change the role of the last owner. Assign another owner first.",
            ));
        }
    }

    // Update the role
    sqlx::query("UPDATE team_members SET role = ? WHERE team_id = ? AND user_id = ?")
        .bind(&new_role)
        .bind(&team_id)
        .bind(&user_id)
        .execute(&state.db)
        .await
        .map_err(|e| {
            tracing::error!("Failed to update member role: {}", e);
            ApiError::database("Failed to update member role")
        })?;

    // Get the updated member with user details
    let member = sqlx::query_as::<_, TeamMemberWithUser>(
        r#"
        SELECT tm.id, tm.team_id, tm.user_id, tm.role, tm.created_at,
               u.name as user_name, u.email as user_email
        FROM team_members tm
        INNER JOIN users u ON tm.user_id = u.id
        WHERE tm.team_id = ? AND tm.user_id = ?
        "#,
    )
    .bind(&team_id)
    .bind(&user_id)
    .fetch_one(&state.db)
    .await?;

    // Log audit event for role change
    if let Err(e) = log_team_audit(
        &state.db,
        &team_id,
        Some(&user.id),
        TeamAuditAction::RoleChanged,
        TeamAuditResourceType::Member,
        Some(&user_id),
        Some(serde_json::json!({
            "email": &member.user_email,
            "old_role": target_membership.role,
            "new_role": &new_role,
            "changed_by": &user.email
        })),
    )
    .await
    {
        tracing::error!("Failed to log role change audit: {}", e);
    }

    tracing::info!(
        "Updated {}'s role to {} in team {}",
        member.user_email,
        member.role,
        team_id
    );

    Ok(Json(member))
}

/// Remove a member from a team
pub async fn remove_member(
    State(state): State<Arc<AppState>>,
    Path((team_id, user_id)): Path<(String, String)>,
    user: User,
) -> Result<StatusCode, ApiError> {
    // Validate IDs
    if let Err(e) = validate_uuid(&team_id, "team_id") {
        return Err(ApiError::validation_field("team_id", e));
    }
    if let Err(e) = validate_uuid(&user_id, "user_id") {
        return Err(ApiError::validation_field("user_id", e));
    }

    // Get the target member
    let target_membership = get_user_team_membership(&state.db, &team_id, &user_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Team member not found"))?;
    let target_role = target_membership.role.clone();

    // Allow self-removal (leaving the team)
    if user_id != user.id {
        // Check user has permission to manage members
        let membership =
            require_team_ability(&state.db, &team_id, &user.id, Some(Ability::TeamManage)).await?;

        // Check user can manage the target's role
        if !can_manage_role(&state.db, &team_id, &membership.role, &target_role).await? {
            return Err(ApiError::forbidden(
                "You don't have permission to remove this member",
            ));
        }
    }

    // Cannot remove the last owner
    if role_is_owner(&target_role) {
        let owner_count: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM team_members WHERE team_id = ? AND role = 'owner'",
        )
        .bind(&team_id)
        .fetch_one(&state.db)
        .await?;

        if owner_count.0 <= 1 {
            return Err(ApiError::bad_request(
                "Cannot remove the last owner. Assign another owner first or delete the team.",
            ));
        }
    }

    // Get user details for audit log before removing
    let removed_user: Option<User> = sqlx::query_as("SELECT * FROM users WHERE id = ?")
        .bind(&user_id)
        .fetch_optional(&state.db)
        .await?;

    // Remove the member
    let result = sqlx::query("DELETE FROM team_members WHERE team_id = ? AND user_id = ?")
        .bind(&team_id)
        .bind(&user_id)
        .execute(&state.db)
        .await?;

    if result.rows_affected() == 0 {
        return Err(ApiError::not_found("Team member not found"));
    }

    // Log audit event for member removal
    let removed_email = removed_user
        .as_ref()
        .map(|u| u.email.as_str())
        .unwrap_or("unknown");
    let removed_name = removed_user.as_ref().map(|u| u.name.as_str()).unwrap_or("");
    let is_self_removal = user_id == user.id;

    if let Err(e) = log_team_audit(
        &state.db,
        &team_id,
        Some(&user.id),
        TeamAuditAction::MemberRemoved,
        TeamAuditResourceType::Member,
        Some(&user_id),
        Some(serde_json::json!({
            "email": removed_email,
            "name": removed_name,
            "role": target_membership.role,
            "removed_by": &user.email,
            "self_removal": is_self_removal
        })),
    )
    .await
    {
        tracing::error!("Failed to log member removal audit: {}", e);
    }

    tracing::info!("Removed user {} from team {}", user_id, team_id);

    Ok(StatusCode::NO_CONTENT)
}

/// Create a single-use password reset link for a team member.
///
/// Instance admins only: accounts are shared between teams, so a team admin
/// holding this link could take over the member's access to other teams. The
/// current password and sessions keep working until the link is used.
pub async fn create_member_password_reset(
    State(state): State<Arc<AppState>>,
    Path((team_id, user_id)): Path<(String, String)>,
    client_ip: ClientIp,
    user: User,
) -> Result<Json<MemberPasswordResetResponse>, ApiError> {
    if let Err(e) = validate_uuid(&team_id, "team_id") {
        return Err(ApiError::validation_field("team_id", e));
    }
    if let Err(e) = validate_uuid(&user_id, "user_id") {
        return Err(ApiError::validation_field("user_id", e));
    }
    if !is_privileged_user(&user) {
        return Err(ApiError::forbidden(
            "Only instance admins can reset a member's password",
        ));
    }
    // Changing your own password asks for the current one; don't offer a way around it.
    if user_id == user.id {
        return Err(ApiError::bad_request(
            "Change your own password under Account > Security",
        ));
    }

    get_user_team_membership(&state.db, &team_id, &user_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Team member not found"))?;
    let target: User = sqlx::query_as("SELECT * FROM users WHERE id = ?")
        .bind(&user_id)
        .fetch_one(&state.db)
        .await?;
    if target.password_hash.is_empty() {
        return Err(ApiError::bad_request(
            "This account has no password (managed via SSO)",
        ));
    }

    let (token, expires_at) = issue_password_reset_token(&state.db, &target.id).await?;
    let reset_path = format!("/reset-password?token={token}");

    // Best effort: the admin gets the link either way.
    let email_service = crate::notifications::SystemEmailService::from_state(&state);
    let mut email_sent = false;
    if email_service.is_available().await {
        let reset_url = format!("{}{}", state.config.dashboard_base_url(), reset_path);
        match email_service
            .send_password_reset_email(
                &target.email,
                &target.name,
                &reset_url,
                RESET_TOKEN_TTL_MINUTES,
            )
            .await
        {
            Ok(()) => email_sent = true,
            Err(e) => {
                tracing::error!(to = %target.email, error = %e, "Failed to send password reset email")
            }
        }
    }

    audit_log(
        &state,
        actions::AUTH_PASSWORD_RESET_REQUEST,
        resource_types::USER,
        Some(&target.id),
        Some(&target.email),
        Some(&user.id),
        client_ip.as_deref(),
        Some(serde_json::json!({
            "requested_by": &user.email,
            "team_id": &team_id,
            "email_sent": email_sent
        })),
    )
    .await;

    Ok(Json(MemberPasswordResetResponse {
        reset_path,
        expires_at,
        email_sent,
    }))
}
