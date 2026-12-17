mod auth;
mod bridge;
mod db;
mod email;
mod error;
mod httpc;
mod jwt;
mod mfa;
mod notify;
mod realtime_do;
mod recurrence;
mod routes;
mod todoist;
mod totp;

use crate::error::{ApiError, ApiResult};
use crate::routes::{
    auth_routes, bridge as bridge_routes, chores, circles, extras, mcp, misc, oauth, payments,
    integrations, realtime, resource, rewards, static_routes, storage, things, users,
};
use serde_json::json;
use worker::*;

#[event(fetch)]
pub async fn main(mut req: Request, env: Env, ctx: Context) -> Result<Response> {
    let origin = req.headers().get("Origin").ok().flatten();
    if req.method() == Method::Options {
        return Ok(preflight(&env, origin));
    }
    let mut response = match dispatch(req, &env, &ctx).await {
        Ok(r) => r,
        Err(e) => e.to_response(),
    };
    add_cors(&env, origin, &mut response);
    Ok(response)
}

fn allowed_origins(env: &Env) -> Vec<String> {
    env.var("CORS_ALLOW_ORIGINS")
        .map(|v| {
            v.to_string()
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_else(|_| vec!["*".to_string()])
}

fn allowed_origin(origin: Option<&str>, env: &Env) -> Option<String> {
    let origin = origin?;
    let allowed = allowed_origins(env);
    if allowed.iter().any(|a| a == "*" || a == origin) {
        Some(origin.to_string())
    } else {
        None
    }
}

fn cors_headers(origin: Option<&str>, env: &Env, headers: &Headers) {
    if let Some(origin) = allowed_origin(origin, env) {
        let _ = headers.set("Access-Control-Allow-Origin", &origin);
        let _ = headers.set("Access-Control-Allow-Credentials", "true");
        let _ = headers.set("Vary", "Origin");
    }
    let _ = headers.set(
        "Access-Control-Allow-Headers",
        "Authorization, secretkey, Cache-Control, Content-Type, Accept, X-Impersonate-User-ID, refresh_token, MCP-Protocol-Version, Mcp-Method, Mcp-Name",
    );
    let _ = headers.set("Access-Control-Allow-Methods", "GET, POST, PUT, PATCH, DELETE, OPTIONS");
    let _ = headers.set("Access-Control-Expose-Headers", "Content-Type");
}

fn preflight(env: &Env, origin: Option<String>) -> Response {
    let headers = Headers::new();
    cors_headers(origin.as_deref(), env, &headers);
    Response::empty()
        .map(|r| r.with_status(204).with_headers(headers))
        .unwrap_or_else(|_| unreachable!())
}

fn add_cors(env: &Env, origin: Option<String>, resp: &mut Response) {
    let headers = resp.headers_mut();
    cors_headers(origin.as_deref(), env, headers);
}

async fn dispatch(req: Request, env: &Env, ctx: &Context) -> ApiResult<Response> {
    let method = req.method().clone();
    let url = req.url().map_err(|e| ApiError::bad_request(e.to_string()))?;
    let path = url.path().trim_end_matches('/').to_string();
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let m = match method {
        Method::Get => "GET",
        Method::Post => "POST",
        Method::Put => "PUT",
        Method::Patch => "PATCH",
        Method::Delete => "DELETE",
        Method::Head => "HEAD",
        _ => "OTHER",
    };

    match (m, segs.as_slice()) {
        // ── Health ──────────────────────────────────────────────────────────
        ("GET", ["api", "v1", "health"]) | ("GET", ["health"]) => resource::health(req, env.clone()).await,
        ("GET", ["api", "v1", "resource"]) => resource::get_resource(req, env.clone()).await,

        // ── Auth (public) ───────────────────────────────────────────────────
        ("POST", ["api", "v1", "auth"]) | ("POST", ["api", "v1", "auth", "signup"]) => {
            auth_routes::signup(req, env.clone()).await
        }
        ("POST", ["api", "v1", "auth", "login"]) => auth_routes::login(req, env.clone()).await,
        ("POST", ["api", "v1", "auth", "login", "legacy"]) => {
            auth_routes::login_legacy(req, env.clone()).await
        }
        ("POST", ["api", "v1", "auth", "refresh"]) => auth_routes::refresh(req, env.clone()).await,
        ("POST", ["api", "v1", "auth", "logout"]) => auth_routes::logout(req, env.clone()).await,
        ("POST", ["api", "v1", "auth", "reset"]) => auth_routes::request_reset(req, env.clone()).await,
        ("POST", ["api", "v1", "auth", "password"]) => auth_routes::reset_password(req, env.clone()).await,
        ("POST", ["api", "v1", "auth", "mfa", "verify"]) => auth_routes::mfa_verify(req, env.clone()).await,
        ("POST", ["api", "v1", "auth", "revoke-all"]) => auth_routes::revoke_all(req, env.clone()).await,
        ("POST", ["api", "v1", "auth", provider, "callback"]) => {
            oauth::callback(req, env.clone(), provider).await
        }

        // ── Users ───────────────────────────────────────────────────────────
        ("GET", ["api", "v1", "users"]) => users::get_all_users(req, env.clone()).await,
        ("GET", ["api", "v1", "users", "profile"]) => users::get_profile(req, env.clone()).await,
        ("PUT", ["api", "v1", "users"]) => users::update_user(req, env.clone()).await,
        ("POST", ["api", "v1", "users", "tokens"]) => users::create_token(req, env.clone()).await,
        ("GET", ["api", "v1", "users", "tokens"]) => users::list_tokens(req, env.clone()).await,
        ("GET", ["api", "v1", "users", "tokens", "scopes"]) => users::token_scopes(),
        ("PUT", ["api", "v1", "users", "tokens", id]) => users::update_token(req, env.clone(), id).await,
        ("DELETE", ["api", "v1", "users", "tokens", id]) => users::delete_token(req, env.clone(), id).await,
        ("PUT", ["api", "v1", "users", "webhook"]) => users::set_webhook(req, env.clone()).await,
        ("PUT", ["api", "v1", "users", "targets"]) => users::update_target(req, env.clone()).await,
        ("GET", ["api", "v1", "users", "notifications", "preferences"]) => {
            users::get_notification_prefs(req, env.clone()).await
        }
        ("PUT", ["api", "v1", "users", "notifications", "preferences"]) => {
            users::update_notification_prefs(req, env.clone()).await
        }
        ("PUT", ["api", "v1", "users", "change_password"]) => {
            auth_routes::change_password(req, env.clone()).await
        }
        ("GET", ["api", "v1", "users", "storage"]) => users::storage_usage(req, env.clone()).await,
        ("GET", ["api", "v1", "users", "karma"]) => extras::get_karma(req, env.clone()).await,
        ("GET", ["api", "v1", "users", "goal"]) => extras::get_goal(req, env.clone()).await,
        ("PUT", ["api", "v1", "users", "goal"]) => extras::set_goal(req, env.clone()).await,
        ("POST", ["api", "v1", "users", "logout"]) => auth_routes::logout(req, env.clone()).await,
        ("GET", ["api", "v1", "users", "mfa", "status"]) => users::mfa_status(req, env.clone()).await,
        ("POST", ["api", "v1", "users", "mfa", "setup"]) => users::mfa_setup(req, env.clone()).await,
        ("POST", ["api", "v1", "users", "mfa", "confirm"]) => users::mfa_confirm(req, env.clone()).await,
        ("POST", ["api", "v1", "users", "mfa", "disable"]) => users::mfa_disable(req, env.clone()).await,
        ("POST", ["api", "v1", "users", "delete", "check"]) => users::delete_check(req, env.clone()).await,
        ("DELETE", ["api", "v1", "users", "delete"]) => users::delete_account(req, env.clone()).await,
        ("GET", ["api", "v1", "users", "subaccounts"]) => users::list_subaccounts(req, env.clone()).await,
        ("POST", ["api", "v1", "users", "subaccounts"]) => users::create_subaccount(req, env.clone()).await,
        ("PUT", ["api", "v1", "users", "subaccounts", "password"]) => {
            users::update_subaccount_password(req, env.clone()).await
        }
        ("DELETE", ["api", "v1", "users", "subaccounts", id]) => {
            users::delete_subaccount(req, env.clone(), id).await
        }
        ("POST", ["api", "v1", "users", "profile_photo"]) => {
            users::profile_photo(req, env.clone()).await
        }
        ("GET", ["api", "v1", "users", id]) => users::get_user(req, env.clone(), id).await,

        // ── Circles ─────────────────────────────────────────────────────────
        ("GET", ["api", "v1", "circles"]) => circles::get_circles(req, env.clone()).await,
        ("GET", ["api", "v1", "circles", "members"]) => circles::get_members(req, env.clone()).await,
        ("GET", ["api", "v1", "circles", "members", "requests"]) => {
            circles::pending_members(req, env.clone()).await
        }
        ("PUT", ["api", "v1", "circles", "members", "role"]) => {
            circles::change_role(req, env.clone()).await
        }
        ("PUT", ["api", "v1", "circles", "members", "requests", "accept"]) => {
            circles::accept_request(req, env.clone()).await
        }
        ("DELETE", ["api", "v1", "circles", "members", "requests", "decline"]) => {
            circles::decline_request(req, env.clone()).await
        }
        ("POST", ["api", "v1", "circles", "join"]) => circles::join_circle(req, env.clone()).await,
        ("DELETE", ["api", "v1", "circles", "leave"]) => circles::leave_circle(req, env.clone()).await,
        ("POST", ["api", "v1", "circles", id, "members", "points", "redeem"]) => {
            circles::redeem_points(req, env.clone(), id).await
        }
        ("DELETE", ["api", "v1", "circles", id, "members", "delete"]) => {
            circles::delete_member(req, env.clone(), id).await
        }

        // ── Chores: static paths first ──────────────────────────────────────
        ("GET", ["api", "v1", "chores"]) => chores::get_chores(req, env.clone()).await,
        ("GET", ["api", "v1", "chores", "archived"]) => chores::get_archived(req, env.clone()).await,
        ("GET", ["api", "v1", "chores", "history"]) => chores::get_history(req, env.clone()).await,
        ("POST", ["api", "v1", "chores"]) => chores::create_chore(req, env.clone()).await,
        ("POST", ["api", "v1", "chores", "bulk"]) => chores::bulk_create_chores(req, env.clone()).await,
        ("POST", ["api", "v1", "chores", "quick_add"]) => extras::quick_add(req, env.clone()).await,
        ("GET", ["api", "v1", "chores", "inbox"]) => extras::view_inbox(req, env.clone()).await,
        ("GET", ["api", "v1", "chores", "today"]) => extras::view_today(req, env.clone()).await,
        ("GET", ["api", "v1", "chores", "upcoming"]) => extras::view_upcoming(req, env.clone()).await,
        ("GET", ["api", "v1", "chores", "search"]) => extras::search_chores(req, env.clone()).await,
        ("GET", ["api", "v1", "chores", "filter"]) | ("POST", ["api", "v1", "chores", "filter"]) => {
            extras::filter_chores(req, env.clone()).await
        }
        ("GET", ["api", "v1", "chores", "paged"]) => extras::paged_chores(req, env.clone()).await,
        ("PATCH", ["api", "v1", "chores", "reorder"]) | ("PUT", ["api", "v1", "chores", "reorder"]) => {
            extras::reorder_chores(req, env.clone()).await
        }
        ("GET", ["api", "v1", "chores", "completed"]) => extras::completed_chores(req, env.clone()).await,
        ("POST", ["api", "v1", "chores", "bulk", "delete"]) => extras::bulk_delete(req, env.clone()).await,
        ("POST", ["api", "v1", "chores", "bulk", "update"]) => extras::bulk_update(req, env.clone()).await,
        ("POST", ["api", "v1", "chores", "bulk", "move"]) => extras::bulk_move(req, env.clone()).await,
        ("POST", ["api", "v1", "chores", "bulk", "label"]) => extras::bulk_label(req, env.clone()).await,
        ("PUT", ["api", "v1", "chores"]) => chores::edit_chore(req, env.clone()).await,
        ("GET", ["api", "v1", "chores", "calendar", "url"]) => {
            storage::get_calendar_url(req, env.clone()).await
        }
        ("POST", ["api", "v1", "chores", "calendar", "url"]) => {
            storage::create_calendar_url(req, env.clone()).await
        }
        ("POST", ["api", "v1", "chores", "calendar", "url", "rotate"]) => {
            storage::rotate_calendar_url(req, env.clone()).await
        }
        ("DELETE", ["api", "v1", "chores", "calendar", "url"]) => {
            storage::revoke_calendar_url(req, env.clone()).await
        }
        ("GET", ["api", "v1", "chores", "calendar", token]) => storage::serve_calendar(env.clone(), token).await,

        ("GET", ["api", "v1", "chores", id]) => chores::get_chore(req, env.clone(), id).await,
        ("DELETE", ["api", "v1", "chores", id]) => chores::delete_chore(req, env.clone(), id).await,
        ("GET", ["api", "v1", "chores", id, "details"]) => {
            chores::get_chore_details(req, env.clone(), id).await
        }
        ("POST", ["api", "v1", "chores", id, "restore"]) => {
            extras::restore_chore(req, env.clone(), id).await
        }
        ("GET", ["api", "v1", "chores", id, "reminders"]) => {
            extras::list_reminders(req, env.clone(), id).await
        }
        ("POST", ["api", "v1", "chores", id, "reminders"]) => {
            extras::create_reminder(req, env.clone(), id).await
        }
        ("DELETE", ["api", "v1", "chores", id, "reminders", rid]) => {
            extras::delete_reminder(req, env.clone(), id, rid).await
        }
        ("GET", ["api", "v1", "chores", id, "comments"]) => {
            extras::list_comments(req, env.clone(), id).await
        }
        ("POST", ["api", "v1", "chores", id, "comments"]) => {
            extras::create_comment(req, env.clone(), id).await
        }
        ("PUT", ["api", "v1", "chores", id, "comments", cid]) => {
            extras::update_comment(req, env.clone(), id, cid).await
        }
        ("DELETE", ["api", "v1", "chores", id, "comments", cid]) => {
            extras::delete_comment(req, env.clone(), id, cid).await
        }
        ("POST", ["api", "v1", "chores", id, "subtasks"]) => {
            extras::create_subtask(req, env.clone(), id).await
        }
        ("PUT", ["api", "v1", "chores", id, "subtasks", sid]) => {
            extras::update_subtask(req, env.clone(), id, sid).await
        }
        ("DELETE", ["api", "v1", "chores", id, "subtasks", sid]) => {
            extras::delete_subtask(req, env.clone(), id, sid).await
        }
        ("GET", ["api", "v1", "chores", id, "exceptions"]) => {
            extras::list_exceptions(req, env.clone(), id).await
        }
        ("POST", ["api", "v1", "chores", id, "exceptions"]) => {
            extras::create_exception(req, env.clone(), id).await
        }
        ("DELETE", ["api", "v1", "chores", id, "exceptions", eid]) => {
            extras::delete_exception(req, env.clone(), id, eid).await
        }
        ("POST", ["api", "v1", "chores", id, "do"]) => {
            chores::complete_chore(req, env.clone(), id).await
        }
        ("POST", ["api", "v1", "chores", id, "skip"]) => chores::skip_chore(req, env.clone(), id).await,
        ("POST", ["api", "v1", "chores", id, "undo"]) => chores::undo_chore(req, env.clone(), id).await,
        ("POST", ["api", "v1", "chores", id, "approve"]) => {
            chores::approve_chore(req, env.clone(), id).await
        }
        ("POST", ["api", "v1", "chores", id, "reject"]) => {
            chores::reject_chore(req, env.clone(), id).await
        }
        ("POST", ["api", "v1", "chores", id, "nudge"]) => chores::send_nudge(req, env.clone(), id).await,
        ("PUT", ["api", "v1", "chores", id, "priority"]) => {
            chores::update_priority(req, env.clone(), id).await
        }
        ("PUT", ["api", "v1", "chores", id, "assignee"]) => {
            chores::update_assignee(req, env.clone(), id).await
        }
        ("PUT", ["api", "v1", "chores", id, "dueDate"]) => {
            chores::update_due_date(req, env.clone(), id).await
        }
        ("PUT", ["api", "v1", "chores", id, "archive"]) => {
            chores::archive_chore(req, env.clone(), id).await
        }
        ("PUT", ["api", "v1", "chores", id, "unarchive"]) => {
            chores::unarchive_chore(req, env.clone(), id).await
        }
        ("PUT", ["api", "v1", "chores", id, "subtask"]) => {
            chores::update_subtask_completed(req, env.clone(), id).await
        }
        ("GET", ["api", "v1", "chores", id, "history"]) => {
            chores::get_chore_history(req, env.clone(), id).await
        }
        ("PUT", ["api", "v1", "chores", id, "history", hid]) => {
            chores::modify_history(req, env.clone(), id, hid).await
        }
        ("DELETE", ["api", "v1", "chores", id, "history", hid]) => {
            chores::delete_history(req, env.clone(), id, hid).await
        }
        ("GET", ["api", "v1", "chores", id, "timer"]) => chores::get_timer(req, env.clone(), id).await,
        ("PUT", ["api", "v1", "chores", id, "start"]) => chores::start_chore(req, env.clone(), id).await,
        ("PUT", ["api", "v1", "chores", id, "pause"]) => chores::pause_chore(req, env.clone(), id).await,
        ("PUT", ["api", "v1", "chores", id, "timer", "reset"]) => {
            chores::reset_timer(req, env.clone(), id).await
        }
        ("PUT", ["api", "v1", "chores", id, "timer", sid]) => {
            chores::update_time_session(req, env.clone(), id, sid).await
        }
        ("DELETE", ["api", "v1", "chores", id, "timer", sid]) => {
            chores::delete_time_session(req, env.clone(), id, sid).await
        }
        ("GET", ["api", "v1", "chores", id, "attachments"]) => {
            storage::list_chore_attachments(req, env.clone(), id).await
        }
        ("DELETE", ["api", "v1", "chores", id, "attachments"]) => {
            storage::delete_chore_attachment(req, env.clone(), id).await
        }

        // ── Things ──────────────────────────────────────────────────────────
        ("GET", ["api", "v1", "things"]) => things::get_things(req, env.clone()).await,
        ("POST", ["api", "v1", "things"]) => things::create_thing(req, env.clone()).await,
        ("PUT", ["api", "v1", "things"]) => things::update_thing(req, env.clone()).await,
        ("PUT", ["api", "v1", "things", id, "state"]) => {
            things::update_thing_state(req, env.clone(), id).await
        }
        ("GET", ["api", "v1", "things", id, "history"]) => {
            things::get_thing_history(req, env.clone(), id).await
        }
        ("DELETE", ["api", "v1", "things", id]) => things::delete_thing(req, env.clone(), id).await,

        // ── Labels ──────────────────────────────────────────────────────────
        ("GET", ["api", "v1", "labels"]) => misc::get_labels(req, env.clone()).await,
        ("POST", ["api", "v1", "labels"]) => misc::create_label(req, env.clone()).await,
        ("PUT", ["api", "v1", "labels"]) => misc::update_label(req, env.clone()).await,
        ("DELETE", ["api", "v1", "labels", id]) => misc::delete_label(req, env.clone(), id).await,

        // ── Filters ─────────────────────────────────────────────────────────
        ("GET", ["api", "v1", "filters"]) => misc::get_filters(req, env.clone()).await,
        ("POST", ["api", "v1", "filters"]) => misc::create_filter(req, env.clone()).await,
        ("GET", ["api", "v1", "filters", "pinned"]) => misc::get_pinned_filters(req, env.clone()).await,
        ("GET", ["api", "v1", "filters", "by-usage"]) => misc::get_filters_by_usage(req, env.clone()).await,
        ("GET", ["api", "v1", "filters", id]) => misc::get_filter(req, env.clone(), id).await,
        ("PUT", ["api", "v1", "filters", id]) => misc::update_filter(req, env.clone(), id).await,
        ("DELETE", ["api", "v1", "filters", id]) => misc::delete_filter(req, env.clone(), id).await,
        ("GET", ["api", "v1", "filters", id, "chores"]) => extras::run_saved_filter(req, env.clone(), id).await,
        ("POST", ["api", "v1", "filters", id, "toggle-pin"]) => {
            misc::toggle_filter_pin(req, env.clone(), id).await
        }

        // ── Projects ────────────────────────────────────────────────────────
        ("GET", ["api", "v1", "projects"]) => misc::get_projects(req, env.clone()).await,
        ("GET", ["api", "v1", "projects", "templates"]) => extras::list_templates(req, env.clone()).await,
        ("POST", ["api", "v1", "projects", "templates"]) => extras::create_template(req, env.clone()).await,
        ("DELETE", ["api", "v1", "projects", "templates", tid]) => extras::delete_template(req, env.clone(), tid).await,
        ("POST", ["api", "v1", "projects", "from-template", tid]) => extras::project_from_template(req, env.clone(), tid).await,
        ("POST", ["api", "v1", "projects", id, "duplicate"]) => extras::duplicate_project(req, env.clone(), id).await,
        ("GET", ["api", "v1", "projects", id, "members"]) => extras::list_project_members(req, env.clone(), id).await,
        ("POST", ["api", "v1", "projects", id, "members"]) => extras::add_project_member(req, env.clone(), id).await,
        ("DELETE", ["api", "v1", "projects", id, "members", uid]) => extras::remove_project_member(req, env.clone(), id, uid).await,
        ("POST", ["api", "v1", "projects"]) => misc::create_project(req, env.clone()).await,
        ("PUT", ["api", "v1", "projects", id]) => misc::update_project(req, env.clone(), id).await,
        ("DELETE", ["api", "v1", "projects", id]) => misc::delete_project(req, env.clone(), id).await,
        ("POST", ["api", "v1", "projects", id, "access-preview"]) => {
            misc::preview_project_access(req, env.clone()).await
        }
        ("GET", ["api", "v1", "projects", id, "sections"]) => {
            misc::get_sections(req, env.clone(), id).await
        }
        ("POST", ["api", "v1", "projects", id, "sections"]) => {
            misc::create_section(req, env.clone(), id).await
        }
        ("PUT", ["api", "v1", "projects", id, "sections", sid]) => {
            misc::rename_section(req, env.clone(), id, sid).await
        }
        ("PUT", ["api", "v1", "projects", id, "sections", sid, "move"]) => {
            misc::move_section(req, env.clone(), id, sid).await
        }
        ("DELETE", ["api", "v1", "projects", id, "sections", sid]) => {
            misc::delete_section(req, env.clone(), id, sid).await
        }
        ("PUT", ["api", "v1", "projects", id, "board", "chores", cid, "move"]) => {
            misc::move_chore(req, env.clone(), id, cid).await
        }

        // ── Rewards ─────────────────────────────────────────────────────────
        ("GET", ["api", "v1", "rewards"]) => rewards::get_rewards(req, env.clone()).await,
        ("POST", ["api", "v1", "rewards"]) => rewards::create_reward(req, env.clone()).await,
        ("GET", ["api", "v1", "rewards", "redemptions"]) => {
            rewards::get_redemptions(req, env.clone()).await
        }
        ("POST", ["api", "v1", "rewards", "redemptions", id, "approve"]) => {
            rewards::approve_redemption(req, env.clone(), id).await
        }
        ("POST", ["api", "v1", "rewards", "redemptions", id, "reject"]) => {
            rewards::reject_redemption(req, env.clone(), id).await
        }
        ("PUT", ["api", "v1", "rewards", id]) => rewards::update_reward(req, env.clone(), id).await,
        ("DELETE", ["api", "v1", "rewards", id]) => rewards::delete_reward(req, env.clone(), id).await,
        ("POST", ["api", "v1", "rewards", id, "redeem"]) => {
            rewards::redeem_reward(req, env.clone(), id).await
        }

        // ── Storage / Assets ────────────────────────────────────────────────
        ("POST", ["api", "v1", "assets", "chore"]) => {
            storage::upload_chore_asset(req, env.clone(), ctx).await
        }
        ("DELETE", ["api", "v1", "assets", "chore"]) => {
            storage::delete_draft_attachment(req, env.clone()).await
        }
        ("GET", ["api", "v1", "assets", rest @ ..]) if !rest.is_empty() => {
            let parts: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            storage::serve_asset(req, env.clone(), &parts).await
        }
        ("GET", ["api", "v1", "files"]) => storage::redirect_asset(req, env.clone()).await,
        ("GET", ["api", "v1", "files", "sign"]) => storage::sign_asset(req, env.clone()).await,

        // ── Devices ─────────────────────────────────────────────────────────
        ("POST", ["api", "v1", "devices", "tokens"]) => {
            storage::register_device_token(req, env.clone()).await
        }
        ("DELETE", ["api", "v1", "devices", "tokens"]) => {
            storage::unregister_device_token(req, env.clone()).await
        }
        ("GET", ["api", "v1", "devices", "tokens"]) => storage::get_device_tokens(req, env.clone()).await,
        ("GET", ["api", "v1", "devices", "count"]) => storage::get_device_count(req, env.clone()).await,
        ("PUT", ["api", "v1", "devices", "tokens", device_id, "activity"]) => {
            storage::update_device_activity(req, env.clone(), device_id).await
        }

        // ── Payments ────────────────────────────────────────────────────────
        ("GET", ["api", "v1", "payments", "create-subscription"]) => {
            payments::create_subscription(req, env.clone()).await
        }
        ("POST", ["api", "v1", "payments", "cancel-subscription"]) => {
            payments::cancel_subscription(req, env.clone()).await
        }
        ("POST", ["webhooks", "stripe"]) => payments::stripe_webhook(req, env.clone()).await,
        ("POST", ["webhooks", "revenuecat"]) => payments::revenuecat_webhook(req, env.clone()).await,

        // ── Realtime ────────────────────────────────────────────────────────
        ("GET", ["api", "v1", "realtime", "sse", "ticket"]) => {
            realtime::sse_ticket(req, env.clone()).await
        }
        ("GET", ["api", "v1", "realtime", "sse"]) => realtime::sse(req, env.clone()).await,
        ("GET", ["api", "v1", "realtime", "ws"]) => realtime::ws(req, env.clone()).await,

        // ── Optional integrations (Calendar / AI / Locations) ──────────────
        ("GET", ["api", "v1", "calendar", "google", "connect"]) => {
            integrations::google_connect(req, env.clone()).await
        }
        ("GET", ["api", "v1", "calendar", "google", "callback"]) => {
            integrations::google_callback(req, env.clone()).await
        }
        ("GET", ["api", "v1", "calendar", "google", "status"]) => {
            integrations::google_status(req, env.clone()).await
        }
        ("POST", ["api", "v1", "calendar", "google", "sync"]) => {
            integrations::google_sync(req, env.clone()).await
        }
        ("POST", ["api", "v1", "calendar", "google", "disconnect"]) => {
            integrations::google_disconnect(req, env.clone()).await
        }
        ("POST", ["api", "v1", "ai", "suggest"]) => integrations::ai_suggest(req, env.clone()).await,
        ("POST", ["api", "v1", "locations", "evaluate"]) => {
            integrations::evaluate_locations(req, env.clone()).await
        }
        ("GET", ["api", "v1", "chores", id, "locations"]) => {
            integrations::list_locations(req, env.clone(), id).await
        }
        ("POST", ["api", "v1", "chores", id, "locations"]) => {
            integrations::create_location(req, env.clone(), id).await
        }
        ("DELETE", ["api", "v1", "chores", id, "locations", lid]) => {
            integrations::delete_location(req, env.clone(), id, lid).await
        }

        // ── Bridge ──────────────────────────────────────────────────────────
        ("GET", ["api", "v1", "bridge", "status"]) => bridge_routes::get_status(req, env.clone()).await,
        ("POST", ["api", "v1", "bridge", "connect"]) => bridge_routes::connect(req, env.clone()).await,
        ("POST", ["api", "v1", "bridge", "disconnect"]) => bridge_routes::disconnect(req, env.clone()).await,
        ("POST", ["api", "v1", "bridge", "rotate"]) => bridge_routes::rotate(req, env.clone()).await,

        // ── Favorites / Webhooks / Inbound ─────────────────────────────────
        ("GET", ["api", "v1", "favorites"]) => extras::list_favorites(req, env.clone()).await,
        ("POST", ["api", "v1", "favorites"]) => extras::add_favorite(req, env.clone()).await,
        ("DELETE", ["api", "v1", "favorites", entity_type, entity_id]) => {
            extras::remove_favorite(req, env.clone(), entity_type, entity_id).await
        }
        ("GET", ["api", "v1", "webhooks", "deliveries"]) => extras::list_webhook_deliveries(req, env.clone()).await,
        ("POST", ["api", "v1", "webhooks", "test"]) => extras::test_webhook(req, env.clone()).await,
        ("POST", ["api", "v1", "webhooks", "replay", id]) => extras::replay_webhook(req, env.clone(), id).await,
        ("POST", ["api", "v1", "inbound", "email"]) => extras::inbound_email(req, env.clone()).await,

        // ── Sync ────────────────────────────────────────────────────────────
        ("GET", ["api", "v1", "sync", "changes"]) => storage::get_changes(req, env.clone()).await,

        // ── External API (eapi) ─────────────────────────────────────────────
        ("GET", ["eapi", "v1", "chore"]) => chores::get_chores(req, env.clone()).await,
        ("POST", ["eapi", "v1", "chore"]) => chores::create_chore(req, env.clone()).await,
        ("DELETE", ["eapi", "v1", "chore", id]) => chores::delete_chore(req, env.clone(), id).await,
        ("POST", ["eapi", "v1", "chore", id, "complete"]) => {
            chores::complete_chore(req, env.clone(), id).await
        }
        ("PUT", ["eapi", "v1", "chore", id]) => {
            // External update uses the same body shape with an explicit id.
            chores::edit_chore(req, env.clone()).await
        }
        ("GET", ["eapi", "v1", "circle", "members"]) => circles::get_members(req, env.clone()).await,
        ("GET", ["eapi", "v1", "things"]) => {
            things::eapi_get_things(req, env.clone()).await
        }
        ("GET", ["eapi", "v1", "things", id]) => things::eapi_get_thing(req, env.clone(), id).await,
        ("GET", ["eapi", "v1", "things", id, "state"]) | ("GET", ["eapi", "v1", "things", id, "state", "change"]) => {
            things::eapi_change_state(req, env.clone(), id).await
        }

        // ── MCP ─────────────────────────────────────────────────────────────
        ("POST", ["mcp"]) => mcp::handle_mcp(req, env.clone()).await,
        ("GET", ["mcp"]) | ("DELETE", ["mcp"]) => mcp::method_not_allowed(),

        // ── Swagger / Frontend ─────────────────────────────────────────────
        ("GET", ["swagger", rest @ ..]) => {
            static_routes::swagger(req, env.clone(), &rest.join("/")).await
        }
        ("GET", segs) if !segs.starts_with(&["api"]) && !segs.starts_with(&["eapi"]) && !segs.starts_with(&["webhooks"]) => {
            static_routes::serve_frontend(req, env.clone(), &segs.join("/")).await
        }

        _ => Err(ApiError::not_found(format!(
            "Route not found: {} {}",
            m,
            path
        ))),
    }
}

#[event(scheduled)]
pub async fn scheduled(_event: ScheduledEvent, env: Env, _ctx: ScheduleContext) {
    let _ = run_scheduled(&env).await;
}

#[event(queue)]
pub async fn queue_event(batch: MessageBatch<serde_json::Value>, env: Env, _ctx: Context) -> Result<()> {
    notify::process_queue_batch(env, batch).await;
    Ok(())
}

#[event(email)]
pub async fn email_event(message: ForwardableEmailMessage, env: Env, _ctx: Context) -> Result<()> {
    let from = message.from();
    let to = message.to();
    let raw = message.raw_bytes().await.unwrap_or_default();
    let raw_text = String::from_utf8_lossy(&raw).to_string();
    let (subject, text) = extras::parse_raw_email(&raw_text);
    if let Err(e) = extras::create_task_from_inbound(&env, &from, &to, &subject, &text).await {
        console_error!("inbound email failed: {}", e.message);
    }
    Ok(())
}

async fn run_scheduled(env: &Env) -> ApiResult<()> {
    let db = db::database(env)?;
    let now = chrono::Utc::now();
    let now_s = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

    // Cleanup expired sessions, MFA sessions, and password resets.
    let _ = db::execute(&db, "DELETE FROM user_sessions WHERE expires_at < ?1", &[json!(now_s)]).await;
    let _ = db::execute(&db, "DELETE FROM mfa_sessions WHERE expires_at < ?1", &[json!(now_s)]).await;
    let _ = db::execute(&db, "DELETE FROM user_password_resets WHERE expiration_date < ?1", &[json!(now_s)]).await;

    // Create due-date notifications for active chores due within the next 30 minutes.
    let horizon = (now + chrono::Duration::minutes(30)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let due = db::query(
        &db,
        "SELECT * FROM chores WHERE is_active = 1 AND notification = 1 AND next_due_date IS NOT NULL AND next_due_date != '' AND next_due_date >= ?1 AND next_due_date <= ?2",
        &[json!(now_s), json!(horizon)],
    )
    .await?;
    for chore in due {
        let chore_id = db::i64_of(&chore, "id");
        let existing = db::first(
            &db,
            "SELECT id FROM notifications WHERE chore_id = ?1 AND is_sent = 0 AND type != 5 LIMIT 1",
            &[json!(chore_id)],
        )
        .await?;
        if existing.is_some() {
            continue;
        }
        let target = db::opt_i64(&chore, "assigned_to").unwrap_or(0);
        if target == 0 {
            continue;
        }
        let text = format!("'{}' is due soon", db::str_of(&chore, "name"));
        let _ = db::execute(
            &db,
            "INSERT INTO notifications (chore_id, circle_id, user_id, target_id, text, is_sent, type, scheduled_for, created_at) VALUES (?1, ?2, ?3, '', ?4, 0, 5, ?5, ?6)",
            &[
                json!(chore_id),
                json!(db::i64_of(&chore, "circle_id")),
                json!(target),
                json!(text),
                json!(now_s),
                json!(now_s),
            ],
        )
        .await;
    }

    // Turn due per-task reminders into notification rows.
    let due_reminders = db::query(
        &db,
        "SELECT * FROM chore_reminders WHERE is_sent = 0 AND remind_at IS NOT NULL AND remind_at != '' AND remind_at <= ?1 LIMIT 100",
        &[json!(now_s)],
    )
    .await?;
    for reminder in due_reminders {
        let chore_id = db::i64_of(&reminder, "chore_id");
        let uid = db::opt_i64(&reminder, "user_id").unwrap_or(0);
        let chore = db::first(&db, "SELECT * FROM chores WHERE id = ?1", &[json!(chore_id)]).await?;
        let name = chore
            .as_ref()
            .map(|c| db::str_of(c, "name").to_string())
            .unwrap_or_default();
        if uid != 0 {
            let text = format!("'{}' reminder", name);
            let _ = db::execute(
                &db,
                "INSERT INTO notifications (chore_id, circle_id, user_id, target_id, text, is_sent, type, scheduled_for, created_at) VALUES (?1, ?2, ?3, '', ?4, 0, 5, ?5, ?5)",
                &[
                    json!(chore_id),
                    json!(db::i64_of(&reminder, "circle_id")),
                    json!(uid),
                    json!(text),
                    json!(now_s),
                ],
            )
            .await;
        }
        let _ = db::execute(
            &db,
            "UPDATE chore_reminders SET is_sent = 1 WHERE id = ?1",
            &[json!(db::i64_of(&reminder, "id"))],
        )
        .await;
    }

    // Cleanup expired calendar-free drafts older than 24 hours.
    let cutoff = (now - chrono::Duration::hours(24)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let _ = db::execute(&db, "DELETE FROM storage_files WHERE is_draft = 1 AND created_at < ?1", &[json!(cutoff)]).await;

    // Deliver queued notifications, send due digests, and prune stale rows.
    let _ = notify::deliver_pending(env, &db).await;
    let _ = notify::generate_due_digests(env, &db).await;
    let _ = notify::cleanup(env, &db).await;

    // Two-way Google Calendar sync for connected users.
    let _ = integrations::sync_all_calendars(env, &db).await;
    Ok(())
}
