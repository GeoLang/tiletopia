//! Premium feature API routes.
//!
//! Wires up all premium modules into axum routers.

use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use platform_webhook::{PrivateHosts, WebhookUrl, WebhookUrlError, check_webhook_registration};
use serde::Deserialize;
use std::sync::Arc;
use tiletopia_ingest::IngestError;
use uuid::Uuid;

use crate::{
    AppState,
    audit::AuditedResource,
    elevation,
    export::{EXPORT_FORMATS, ExportFormat, ExportJob, ExportStatus},
    scheduler, stac,
    terrain_api::Refusal,
    users, webhooks,
};

/// A refusal carrying the reason as JSON, the same shape the credential path in
/// [`crate::auth`] answers with.
fn refuse_as_json(status: StatusCode, reason: String) -> Refusal {
    (status, Json(serde_json::json!({ "error": reason })))
        .into_response()
        .into()
}

fn bad_json_request(reason: String) -> Refusal {
    refuse_as_json(StatusCode::BAD_REQUEST, reason)
}

/// Webhook subscriptions and their delivery history.
///
/// Creating, changing and deleting one is a write, so it takes the Edit tier
/// like an asset write, plus the creator-or-admin check the handlers do. The
/// reads need a valid token because the answer depends on who is asking: a
/// caller sees its own subscriptions and their deliveries, an admin sees every
/// one, the same stance the asset listing takes.
pub fn webhook_routes() -> Router<Arc<AppState>> {
    let write_routes = Router::new()
        .route("/api/v1/webhooks", post(create_webhook))
        .route(
            "/api/v1/webhooks/{id}",
            axum::routing::put(update_webhook).delete(delete_webhook),
        )
        .layer(middleware::from_fn(users::require_editor));

    Router::new()
        .route("/api/v1/webhooks", get(list_webhooks))
        .route("/api/v1/webhooks/events", get(webhook_event_types))
        .route("/api/v1/webhooks/deliveries", get(list_webhook_deliveries))
        .merge(write_routes)
}

/// Longest target URL accepted, so a URL cannot be used as bulk storage.
const MAX_WEBHOOK_URL_CHARS: usize = 2048;

/// Finished deliveries the history route answers with.
const WEBHOOK_DELIVERY_PAGE: usize = 50;

#[derive(Debug, Deserialize)]
pub struct WebhookSubscriptionRequest {
    pub url: String,
    pub events: Vec<String>,
    /// Absent means active. A paused subscription keeps its row and its secret
    /// and is skipped by delivery.
    #[serde(default = "active_by_default")]
    pub active: bool,
}

fn active_by_default() -> bool {
    true
}

/// The request as the fields a subscription is built from, or the refusal. An
/// unknown event name is named back to the caller, never dropped: a subscription
/// that silently wants fewer events than it asked for is worse than a refusal.
async fn parse_webhook_request(
    request: &WebhookSubscriptionRequest,
    private_hosts: PrivateHosts,
) -> Result<(String, Vec<webhooks::WebhookEvent>), Refusal> {
    let url = request.url.trim();
    if url.chars().count() > MAX_WEBHOOK_URL_CHARS {
        return Err(bad_json_request(format!(
            "url must be at most {MAX_WEBHOOK_URL_CHARS} characters"
        )));
    }
    let refuse_url = |error: WebhookUrlError| bad_json_request(error.to_string());
    let parsed = WebhookUrl::parse(url).map_err(refuse_url)?;
    // userinfo in the url puts credentials into the request this server makes
    if !parsed.as_url().username().is_empty() || parsed.as_url().password().is_some() {
        return Err(bad_json_request(
            "url must not carry a username or password".into(),
        ));
    }
    check_webhook_registration(&parsed, private_hosts)
        .await
        .map_err(refuse_url)?;

    if request.events.is_empty() {
        return Err(bad_json_request(
            "a subscription needs at least one event".into(),
        ));
    }
    let mut events = Vec::new();
    for name in &request.events {
        let event = webhooks::WebhookEvent::from_name(name).ok_or_else(|| {
            let known: Vec<&str> = webhooks::WebhookEvent::ALL
                .iter()
                .map(|event| event.name())
                .collect();
            bad_json_request(format!(
                "unknown event '{name}' (expected {})",
                known.join(", ")
            ))
        })?;
        if !events.contains(&event) {
            events.push(event);
        }
    }

    Ok((url.to_string(), events))
}

fn webhook_read_failed(error: sqlx::Error) -> Refusal {
    tracing::error!("reading webhook subscriptions failed: {error}");
    refuse_as_json(
        StatusCode::INTERNAL_SERVER_ERROR,
        "reading the subscriptions failed".into(),
    )
}

fn webhook_write_failed(what: &str, error: sqlx::Error) -> Refusal {
    tracing::error!("{what} a webhook subscription failed: {error}");
    refuse_as_json(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("{what} the subscription failed"),
    )
}

/// The subscription this caller may change, or the refusal. Behind
/// `require_editor`, so a valid token is always present and only the per-row
/// creator-or-admin rule is left to check. A subscription somebody else created
/// is a 404, not a 403: an editor has no business learning that it exists.
async fn writable_subscription(
    state: &AppState,
    id: Uuid,
    headers: &HeaderMap,
) -> Result<webhooks::WebhookSubscription, Refusal> {
    let claims = users::claims_from_headers(headers)
        .map_err(|status| Refusal::from(status.into_response()))?;
    let subscription = state
        .db
        .get_webhook_subscription(id)
        .await
        .map_err(webhook_read_failed)?
        .filter(|subscription| claims.can_admin() || subscription.created_by == claims.sub)
        .ok_or_else(|| refuse_as_json(StatusCode::NOT_FOUND, "no such subscription".into()))?;
    Ok(subscription)
}

/// Register a subscription. The secret is in this response and nowhere else:
/// signing needs it, so it is stored as it is, but no listing hands it back and
/// a lost one is replaced by a new subscription.
async fn create_webhook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<WebhookSubscriptionRequest>,
) -> Result<
    (
        StatusCode,
        Extension<AuditedResource>,
        Json<serde_json::Value>,
    ),
    Refusal,
> {
    // behind require_editor, so a valid token is always present
    let created_by = users::claims_from_headers(&headers)
        .map_err(|status| Refusal::from(status.into_response()))?
        .sub;
    let (url, events) = parse_webhook_request(&request, state.webhooks.private_hosts()).await?;

    let subscription = webhooks::WebhookSubscription {
        id: Uuid::new_v4(),
        url,
        events,
        secret: webhooks::generate_secret(),
        created_by,
        active: request.active,
        created_at: jiff::Timestamp::now(),
    };
    state
        .db
        .create_webhook_subscription(&subscription)
        .await
        .map_err(|error| webhook_write_failed("storing", error))?;

    Ok((
        StatusCode::CREATED,
        Extension(AuditedResource(subscription.id.to_string())),
        Json(serde_json::json!({
            "secret": subscription.secret,
            "warning": "this is the only time the secret is shown",
            "signature_header": webhooks::SIGNATURE_HEADER,
            "subscription": subscription,
        })),
    ))
}

async fn update_webhook(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(request): Json<WebhookSubscriptionRequest>,
) -> Result<Json<serde_json::Value>, Refusal> {
    let mut subscription = writable_subscription(&state, id, &headers).await?;
    let (url, events) = parse_webhook_request(&request, state.webhooks.private_hosts()).await?;

    state
        .db
        .update_webhook_subscription(id, &url, &events, request.active)
        .await
        .map_err(|error| webhook_write_failed("updating", error))?;

    subscription.url = url;
    subscription.events = events;
    subscription.active = request.active;
    Ok(Json(serde_json::json!({ "subscription": subscription })))
}

async fn delete_webhook(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<StatusCode, Refusal> {
    writable_subscription(&state, id, &headers).await?;
    state
        .db
        .delete_webhook_subscription(id)
        .await
        .map_err(|error| webhook_write_failed("deleting", error))?;
    Ok(StatusCode::NO_CONTENT)
}

/// The caller's subscriptions, or every one for an admin, and how many
/// deliveries are waiting for an attempt.
async fn list_webhooks(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Refusal> {
    let claims = users::claims_from_headers(&headers)
        .map_err(|status| Refusal::from(status.into_response()))?;
    let subscriptions: Vec<webhooks::WebhookSubscription> = state
        .db
        .list_webhook_subscriptions()
        .await
        .map_err(webhook_read_failed)?
        .into_iter()
        .filter(|subscription| claims.can_admin() || subscription.created_by == claims.sub)
        .collect();

    Ok(Json(serde_json::json!({
        "subscriptions": subscriptions,
        "pending_deliveries": state.webhooks.pending_count().await,
    })))
}

/// Deliveries this server has finished attempting, newest first, for the
/// caller's own subscriptions or for every one when an admin asks.
async fn list_webhook_deliveries(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Refusal> {
    let claims = users::claims_from_headers(&headers)
        .map_err(|status| Refusal::from(status.into_response()))?;
    let mine: Vec<Uuid> = state
        .db
        .list_webhook_subscriptions()
        .await
        .map_err(webhook_read_failed)?
        .into_iter()
        .filter(|subscription| claims.can_admin() || subscription.created_by == claims.sub)
        .map(|subscription| subscription.id)
        .collect();

    let deliveries: Vec<webhooks::WebhookDelivery> = state
        .webhooks
        .recent_deliveries(WEBHOOK_DELIVERY_PAGE)
        .await
        .into_iter()
        .filter(|delivery| mine.contains(&delivery.subscription_id))
        .collect();

    Ok(Json(serde_json::json!({ "deliveries": deliveries })))
}

/// Every event a subscription can ask for, which is every event the server
/// emits.
async fn webhook_event_types() -> Json<serde_json::Value> {
    let names: Vec<&str> = webhooks::WebhookEvent::ALL
        .iter()
        .map(|event| event.name())
        .collect();
    Json(serde_json::json!({ "event_types": names }))
}

/// Routes for export jobs.
pub fn export_routes() -> Router<Arc<AppState>> {
    // starting an export is compute against an asset, so it sits in the Edit
    // tier alongside upload rather than with the reads below
    let write_routes = Router::new()
        .route("/api/v1/exports", post(create_export))
        .route("/api/v1/exports/{id}", axum::routing::delete(delete_export))
        .layer(middleware::from_fn(users::require_editor));

    Router::new()
        .route("/api/v1/exports", get(list_exports))
        .route("/api/v1/exports/formats", get(export_formats))
        .route("/api/v1/exports/{id}", get(get_export))
        .route("/api/v1/exports/download/{id}", get(download_export))
        .merge(write_routes)
}

async fn list_exports(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let tenant_id = tenant_from_headers(&headers)?;
    let jobs = state.export_engine.list_exports(Some(tenant_id)).await;
    Ok(Json(serde_json::json!({ "exports": jobs })))
}

async fn export_formats() -> Json<serde_json::Value> {
    let formats: Vec<serde_json::Value> = EXPORT_FORMATS
        .iter()
        .map(|f| serde_json::json!({"id": f.id, "name": f.name, "extension": f.extension}))
        .collect();
    Json(serde_json::json!({ "formats": formats }))
}

/// The caller's own id doubles as their tenant, since the JWT carries no tenant
/// claim.
fn tenant_from_headers(headers: &HeaderMap) -> Result<Uuid, StatusCode> {
    let claims = users::claims_from_headers(headers)?;
    Uuid::parse_str(&claims.sub).map_err(|_| StatusCode::UNAUTHORIZED)
}

/// A job the caller owns, or 404 so job ids of other tenants stay invisible.
async fn owned_job(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    id: Uuid,
) -> Result<ExportJob, StatusCode> {
    let tenant_id = tenant_from_headers(headers)?;
    let job = state
        .export_engine
        .get_export(id)
        .await
        .ok_or(StatusCode::NOT_FOUND)?;
    if job.tenant_id != tenant_id {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(job)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateExportRequest {
    asset_id: Uuid,
    format: String,
}

async fn create_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CreateExportRequest>,
) -> Result<(StatusCode, Extension<AuditedResource>, Json<ExportJob>), Refusal> {
    let refused = |status: StatusCode| Refusal::from(status.into_response());
    let tenant_id = tenant_from_headers(&headers).map_err(refused)?;
    let format = ExportFormat::from_id(&req.format).ok_or_else(|| {
        let offered: Vec<&str> = EXPORT_FORMATS.iter().map(|offered| offered.id).collect();
        bad_json_request(format!(
            "format {} is not one this server exports (expected {})",
            req.format,
            offered.join(", ")
        ))
    })?;
    let claims = users::claims_from_headers(&headers).map_err(refused)?;
    crate::viewable_asset(&state, req.asset_id, &claims)
        .await
        .map_err(refused)?;
    let placement = state
        .db
        .list_jobs_for_asset(req.asset_id)
        .await
        .map_err(|_| refused(StatusCode::INTERNAL_SERVER_ERROR))?
        .into_iter()
        .next()
        .map(|tiling| tiling.placement)
        .unwrap_or_default();
    let upload_crs = crate::job_queue::point_cloud_upload_crs(&placement)
        .map_err(|reason| refuse_as_json(StatusCode::UNPROCESSABLE_ENTITY, reason))?;
    let data_dir = state.data_dir.clone();
    let size_check = tokio::task::spawn_blocking({
        let format = format.clone();
        move || crate::export::check_point_cloud_size(&data_dir, req.asset_id, &format)
    })
    .await
    .map_err(|_| refused(StatusCode::INTERNAL_SERVER_ERROR))?;
    match size_check {
        Err(IngestError::PointCloudRefused(reason)) => {
            return Err(refuse_as_json(StatusCode::UNPROCESSABLE_ENTITY, reason));
        }
        Err(error) => tracing::warn!("export of asset {}: {error}", req.asset_id),
        Ok(()) => {}
    }
    if let Err(error) = state.storage.refuse_when_full(&claims.sub).await {
        return Err(refuse_as_json(error.status(), error.to_string()));
    }
    let claim = state.storage.claim(&claims.sub);
    let job = state
        .export_engine
        .create_export(tenant_id, req.asset_id, format, upload_crs)
        .await;

    // encoding runs off the request so the caller can poll the job it just got
    let job_id = job.id;
    let worker_state = Arc::clone(&state);
    tokio::spawn(async move {
        let _export_slot = worker_state
            .export_engine
            .export_slots
            .acquire()
            .await
            .expect("the export semaphore is never closed");
        let _build_slot = worker_state.build_slots.take().await;
        if let Err(reason) = worker_state
            .export_engine
            .execute_export(job_id, &worker_state.db, &worker_state.data_dir, claim)
            .await
        {
            tracing::warn!("export {job_id} failed: {reason}");
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        Extension(AuditedResource(job_id.to_string())),
        Json(job),
    ))
}

async fn get_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<ExportJob>, StatusCode> {
    Ok(Json(owned_job(&state, &headers, id).await?))
}

async fn delete_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, (StatusCode, String)> {
    let job = owned_job(&state, &headers, id)
        .await
        .map_err(|status| (status, String::new()))?;
    if matches!(job.status, ExportStatus::Queued | ExportStatus::Processing) {
        return Err((
            StatusCode::CONFLICT,
            "the export is still being written, delete it when it has ended".to_string(),
        ));
    }
    state
        .export_engine
        .delete_export(&state.data_dir, id)
        .await
        .map_err(|error| {
            tracing::error!("deleting export {id} failed: {error}");
            (StatusCode::INTERNAL_SERVER_ERROR, String::new())
        })?;
    Ok(StatusCode::NO_CONTENT)
}

async fn download_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Response, StatusCode> {
    let job = owned_job(&state, &headers, id).await?;
    // an expired job says so rather than reading as one that never finished:
    // only expire_due sets Expired, and it needs an expires_at to compare
    if let Some(expired_at) = job
        .expires_at
        .filter(|_| job.status == ExportStatus::Expired)
    {
        return Ok((
            StatusCode::GONE,
            Json(serde_json::json!({
                "error": "this export has expired and its files have been retired",
                "expired_at": crate::rfc3339::format(expired_at),
            })),
        )
            .into_response());
    }
    if job.status != ExportStatus::Ready {
        return Err(StatusCode::NOT_FOUND);
    }
    let path = crate::export::exported_file(&state.data_dir, id).ok_or(StatusCode::NOT_FOUND)?;
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(StatusCode::NOT_FOUND)?
        .to_string();
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;

    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
        ],
        Body::from_stream(tokio_util::io::ReaderStream::new(file)),
    )
        .into_response())
}

/// Scheduled jobs, and what the worker has done with them.
///
/// Creating, enabling, disabling and deleting one is a write, so it takes the
/// Edit tier like an asset write, plus the creator-or-admin check the handlers
/// do. The reads need a valid token because the answer depends on who is asking:
/// a caller sees its own jobs, an admin sees every one, the same stance the
/// webhook and asset listings take.
pub fn scheduler_routes() -> Router<Arc<AppState>> {
    let write_routes = Router::new()
        .route("/api/v1/scheduler/jobs", post(create_scheduled_job))
        .route(
            "/api/v1/scheduler/jobs/{id}",
            axum::routing::put(update_scheduled_job).delete(delete_scheduled_job),
        )
        .layer(middleware::from_fn(users::require_editor));

    Router::new()
        .route("/api/v1/scheduler/jobs", get(list_scheduled_jobs))
        .route("/api/v1/scheduler/actions", get(scheduler_action_kinds))
        .route("/api/v1/scheduler/jobs/{id}", get(get_scheduled_job))
        .merge(write_routes)
}

/// Longest job name accepted, so a listing stays readable and a name cannot be
/// used as bulk storage.
const MAX_SCHEDULED_JOB_NAME_CHARS: usize = 120;

#[derive(Debug, Deserialize)]
pub struct CreateScheduledJobRequest {
    pub name: String,
    /// The action, tagged by `kind`. `GET /api/v1/scheduler/actions` lists them.
    pub action: serde_json::Value,
    /// The schedule, tagged by `kind`: `interval`, `cron` or `one_shot`.
    pub schedule: serde_json::Value,
    /// Absent means enabled. A disabled job keeps its row and never comes due.
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
}

fn enabled_by_default() -> bool {
    true
}

/// The request as the name, action and schedule a job is built from, or the
/// refusal. An action or a schedule this server does not run is named back to
/// the caller, never widened to something that parses.
fn parse_scheduled_job_request(
    request: &CreateScheduledJobRequest,
) -> Result<(String, scheduler::ScheduledAction, scheduler::Schedule), Refusal> {
    let name = request.name.trim();
    if name.is_empty() || name.chars().count() > MAX_SCHEDULED_JOB_NAME_CHARS {
        return Err(bad_json_request(format!(
            "name must be 1 to {MAX_SCHEDULED_JOB_NAME_CHARS} characters"
        )));
    }

    let action: scheduler::ScheduledAction = serde_json::from_value(request.action.clone())
        .map_err(|error| {
            bad_json_request(format!(
                "action is not one this server runs (expected {}): {error}",
                scheduler::ScheduledAction::KINDS.join(", ")
            ))
        })?;
    action.check().map_err(bad_json_request)?;

    let schedule: scheduler::Schedule =
        serde_json::from_value(request.schedule.clone()).map_err(|error| {
            bad_json_request(format!(
                "schedule is not one this server keeps (expected {}): {error}",
                scheduler::Schedule::KINDS.join(", ")
            ))
        })?;

    Ok((name.to_string(), action, schedule))
}

#[derive(Debug, Deserialize)]
pub struct UpdateScheduledJobRequest {
    pub enabled: bool,
}

fn scheduled_job_read_failed(error: sqlx::Error) -> Refusal {
    tracing::error!("reading scheduled jobs failed: {error}");
    refuse_as_json(
        StatusCode::INTERNAL_SERVER_ERROR,
        "reading the scheduled jobs failed".into(),
    )
}

fn scheduled_job_write_failed(what: &str, error: sqlx::Error) -> Refusal {
    tracing::error!("{what} a scheduled job failed: {error}");
    refuse_as_json(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("{what} the scheduled job failed"),
    )
}

/// The job this caller may change, or the refusal. Behind `require_editor`, so a
/// valid token is always present and only the per-row creator-or-admin rule is
/// left to check. A job somebody else created is a 404, not a 403: an editor has
/// no business learning that it exists.
async fn writable_scheduled_job(
    state: &AppState,
    id: Uuid,
    headers: &HeaderMap,
) -> Result<scheduler::ScheduledJob, Refusal> {
    let claims = users::claims_from_headers(headers)
        .map_err(|status| Refusal::from(status.into_response()))?;
    state
        .db
        .get_scheduled_job(id)
        .await
        .map_err(scheduled_job_read_failed)?
        .filter(|job| claims.can_admin() || job.created_by == claims.sub)
        .ok_or_else(|| refuse_as_json(StatusCode::NOT_FOUND, "no such scheduled job".into()))
}

/// Schedule a job. The first run comes from the schedule, so a cron expression
/// this server cannot read and a one-shot already in the past are each a 400
/// rather than a row that never runs.
async fn create_scheduled_job(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<CreateScheduledJobRequest>,
) -> Result<
    (
        StatusCode,
        Extension<AuditedResource>,
        Json<serde_json::Value>,
    ),
    Refusal,
> {
    // behind require_editor, so a valid token is always present
    let claims = users::claims_from_headers(&headers)
        .map_err(|status| Refusal::from(status.into_response()))?;

    let (name, action, schedule) = parse_scheduled_job_request(&request)?;
    match &action {
        scheduler::ScheduledAction::RetileAsset { asset_id } => {
            state
                .db
                .get_asset(*asset_id)
                .await
                .map_err(|error| {
                    tracing::error!("reading asset {asset_id} for a scheduled job failed: {error}");
                    refuse_as_json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "reading the asset failed".into(),
                    )
                })?
                .filter(|asset| crate::may_modify_asset(&claims, asset.owner_id.as_deref()))
                .ok_or_else(|| {
                    refuse_as_json(StatusCode::NOT_FOUND, format!("no asset {asset_id}"))
                })?;
        }
        scheduler::ScheduledAction::PruneExportFiles { .. }
        | scheduler::ScheduledAction::PruneFinishedJobs { .. } => {
            if !claims.can_admin() {
                return Err(refuse_as_json(
                    StatusCode::FORBIDDEN,
                    format!("only an admin can schedule {}", action.kind()),
                ));
            }
        }
    }
    let first_run = schedule
        .first_run(jiff::Timestamp::now())
        .map_err(bad_json_request)?;

    let job = scheduler::ScheduledJob {
        id: Uuid::new_v4(),
        name,
        action,
        schedule,
        enabled: request.enabled,
        created_by: claims.sub,
        created_at: jiff::Timestamp::now(),
        next_run: Some(first_run),
        last_run: None,
        last_outcome: None,
        run_count: 0,
        consecutive_failures: 0,
    };
    state
        .db
        .create_scheduled_job(&job)
        .await
        .map_err(|error| scheduled_job_write_failed("storing", error))?;

    Ok((
        StatusCode::CREATED,
        Extension(AuditedResource(job.id.to_string())),
        Json(serde_json::json!({ "job": job })),
    ))
}

/// Enable or disable a job. Enabling one recomputes the next run from now, so a
/// job that sat disabled past its time does not fire the moment it comes back.
async fn update_scheduled_job(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(request): Json<UpdateScheduledJobRequest>,
) -> Result<Json<serde_json::Value>, Refusal> {
    let mut job = writable_scheduled_job(&state, id, &headers).await?;

    let next_run = if request.enabled {
        job.schedule.first_run(jiff::Timestamp::now()).ok()
    } else {
        job.next_run
    };
    state
        .db
        .set_scheduled_job_enabled(id, request.enabled, next_run)
        .await
        .map_err(|error| scheduled_job_write_failed("updating", error))?;

    job.enabled = request.enabled;
    job.next_run = next_run;
    Ok(Json(serde_json::json!({ "job": job })))
}

async fn delete_scheduled_job(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<StatusCode, Refusal> {
    writable_scheduled_job(&state, id, &headers).await?;
    state
        .db
        .delete_scheduled_job(id)
        .await
        .map_err(|error| scheduled_job_write_failed("deleting", error))?;
    Ok(StatusCode::NO_CONTENT)
}

/// The caller's jobs, or every one for an admin, out of the database.
async fn list_scheduled_jobs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Refusal> {
    let claims = users::claims_from_headers(&headers)
        .map_err(|status| Refusal::from(status.into_response()))?;
    let jobs: Vec<scheduler::ScheduledJob> = state
        .db
        .list_scheduled_jobs()
        .await
        .map_err(scheduled_job_read_failed)?
        .into_iter()
        .filter(|job| claims.can_admin() || job.created_by == claims.sub)
        .collect();

    Ok(Json(serde_json::json!({ "jobs": jobs })))
}

async fn get_scheduled_job(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Refusal> {
    let claims = users::claims_from_headers(&headers)
        .map_err(|status| Refusal::from(status.into_response()))?;
    let job = state
        .db
        .get_scheduled_job(id)
        .await
        .map_err(scheduled_job_read_failed)?
        .filter(|job| claims.can_admin() || job.created_by == claims.sub)
        .ok_or_else(|| refuse_as_json(StatusCode::NOT_FOUND, "no such scheduled job".into()))?;
    Ok(Json(serde_json::json!({ "job": job })))
}

/// Every action a job may ask for, which is every action the worker runs.
async fn scheduler_action_kinds() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "action_kinds": scheduler::ScheduledAction::KINDS }))
}

// ─── Gap-closing feature routes ─────────────────────────────────────────────

/// Routes for STAC catalog. The root is this server's own, the collection list
/// and item search are proxies of the configured upstream.
pub fn stac_routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/api/v1/stac", get(stac_root))
        .route("/api/v1/stac/collections", get(stac_collections))
        .route("/api/v1/stac/search", get(stac_search))
}

async fn stac_root() -> Json<serde_json::Value> {
    let catalog = stac::root_catalog(stac::upstream_api().is_some());
    Json(serde_json::json!(catalog))
}

/// The upstream's answer, or its error as the status that error carries.
fn stac_answer(what: &str, result: Result<serde_json::Value, stac::UpstreamError>) -> Response {
    match result {
        Ok(body) => Json(body).into_response(),
        Err(e) => {
            tracing::warn!("stac {what} refused: {e}");
            (
                e.status(),
                Json(serde_json::json!({ "error": e.to_string() })),
            )
                .into_response()
        }
    }
}

/// Ask the configured STAC upstream for its collections. With none configured
/// this refuses, the way search does: a client cannot tell an invented
/// collection from one a catalog holds.
async fn stac_collections() -> Response {
    let listed = async {
        let api = stac::upstream_api().ok_or(stac::UpstreamError::NoUpstream)?;
        stac::collections(&api).await
    };
    stac_answer("collections", listed.await)
}

#[derive(Deserialize)]
struct StacSearchQuery {
    bbox: Option<String>,
    datetime: Option<String>,
    collections: Option<String>,
    limit: Option<u32>,
}

/// Forward an item search to the configured STAC upstream. With none configured
/// this refuses: a viewer drawing footprints has no way to tell invented items
/// from a real catalog's answer.
async fn stac_search(Query(params): Query<StacSearchQuery>) -> Response {
    let searched = async {
        // the request is read before the configuration, so a typo in bbox says
        // so instead of being hidden behind a missing upstream
        let params = stac::SearchParams::from_query(
            params.bbox.as_deref(),
            params.datetime.as_deref(),
            params.collections.as_deref(),
            params.limit,
        )
        .map_err(stac::UpstreamError::BadRequest)?;
        let api = stac::upstream_api().ok_or(stac::UpstreamError::NoUpstream)?;
        stac::search(&api, &params).await
    };
    stac_answer("search", searched.await)
}

/// Routes for elevation service.
///
/// Both read the DEM stores [`crate::elevation`] serves: a loaded grid, a tile
/// staged under the data directory, then the SRTM cache. A location none of
/// them covers is a 404 naming it, never an invented height.
pub fn elevation_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/elevation/point", get(elevation_point))
        .route("/api/v1/elevation/profile", get(elevation_profile))
}

/// Points one profile request may ask for. Each one is a DEM sample, and the
/// route is on the anonymous read surface.
const MAX_PROFILE_POINTS: usize = 512;

#[derive(Deserialize)]
struct ElevationQuery {
    lat: f64,
    lon: f64,
}

async fn elevation_point(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ElevationQuery>,
) -> Result<Json<elevation::ElevationPoint>, Refusal> {
    let (lat, lon) = (params.lat, params.lon);
    if !elevation::on_the_globe(lon, lat) {
        return Err(bad_coordinates());
    }
    let field = state
        .elevation_sources()
        .field([lon, lat, lon, lat])
        .await?;
    Ok(Json(field.point(lat, lon)?))
}

#[derive(Deserialize)]
struct ProfileQuery {
    /// `lon,lat` pairs separated by `;`, in the order they are walked.
    path: String,
}

async fn elevation_profile(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ProfileQuery>,
) -> Result<Json<elevation::ElevationProfile>, Refusal> {
    let path = parse_path(&params.path)?;
    Ok(Json(state.elevation_sources().profile(&path).await?))
}

/// Parse `lon,lat;lon,lat` into the points to walk.
fn parse_path(raw: &str) -> Result<Vec<[f64; 2]>, Refusal> {
    let mut path = Vec::new();
    for pair in raw.split(';').filter(|p| !p.trim().is_empty()) {
        let mut parts = pair.split(',').map(|v| v.trim().parse::<f64>());
        let (Some(Ok(lon)), Some(Ok(lat)), None) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(refuse_request(format!(
                "path point {pair:?} is not lon,lat in degrees"
            )));
        };
        if !elevation::on_the_globe(lon, lat) {
            return Err(bad_coordinates());
        }
        path.push([lon, lat]);
    }
    if path.len() < 2 {
        return Err(refuse_request(
            "path needs at least two lon,lat points separated by ;".into(),
        ));
    }
    if path.len() > MAX_PROFILE_POINTS {
        return Err(refuse_request(format!(
            "path has {} points, past the {MAX_PROFILE_POINTS} point cap",
            path.len()
        )));
    }
    Ok(path)
}

fn bad_coordinates() -> Refusal {
    refuse_request("lon must be within -180..180 and lat within -90..90".into())
}

/// A 400 in the refusal type the elevation handlers answer with.
fn refuse_request(reason: String) -> Refusal {
    (StatusCode::BAD_REQUEST, reason).into_response().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_subscription_to_a_private_address_is_refused_unless_allowed() {
        let request = |url: &str| WebhookSubscriptionRequest {
            url: url.to_string(),
            events: vec!["asset.deleted".to_string()],
            active: true,
        };
        for url in [
            "http://127.0.0.1:9000/hook",
            "http://10.0.0.7/hook",
            "http://169.254.169.254/latest/meta-data/",
        ] {
            assert!(
                parse_webhook_request(&request(url), PrivateHosts::Refused)
                    .await
                    .is_err(),
                "{url}"
            );
        }
        assert!(
            parse_webhook_request(&request("http://93.184.216.34/hook"), PrivateHosts::Refused)
                .await
                .is_ok()
        );
        assert!(
            parse_webhook_request(
                &request("http://127.0.0.1:9000/hook"),
                PrivateHosts::AllowedForTestReceiver
            )
            .await
            .is_ok()
        );
    }

    /// GET a path off the real STAC route table.
    async fn stac_get(uri: &str) -> (StatusCode, serde_json::Value) {
        use tower::ServiceExt;

        let response = stac_routes::<()>()
            .oneshot(
                axum::http::Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    // nothing in this crate sets TILETOPIA_STAC_API, and it is read per request,
    // so these routes see no upstream

    #[tokio::test]
    async fn stac_collections_refuses_with_no_upstream_configured_the_way_search_does() {
        let (status, body) = stac_get("/api/v1/stac/collections").await;

        // a list of invented collections is the bug: a client cannot tell one
        // from a collection a catalog holds
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains(stac::UPSTREAM_API_ENV)
        );
        assert!(body.get("collections").is_none(), "{body}");

        let (search_status, search_body) = stac_get("/api/v1/stac/search").await;
        assert_eq!(status, search_status);
        assert_eq!(body, search_body);
    }

    #[tokio::test]
    async fn the_stac_root_advertises_nothing_it_cannot_answer() {
        let (status, body) = stac_get("/api/v1/stac").await;

        assert_eq!(status, StatusCode::OK);
        let rels: Vec<&str> = body["links"]
            .as_array()
            .unwrap()
            .iter()
            .map(|link| link["rel"].as_str().unwrap())
            .collect();
        assert_eq!(rels, ["self", "root"]);
        let classes: Vec<&str> = body["conformsTo"]
            .as_array()
            .unwrap()
            .iter()
            .map(|class| class.as_str().unwrap())
            .collect();
        assert_eq!(classes, ["https://api.stacspec.org/v1.0.0/core"]);
    }
}
