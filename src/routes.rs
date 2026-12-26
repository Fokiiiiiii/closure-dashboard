use crate::{
    closure_api::{Api, ApiError},
    config::Config,
    html::escape,
    i18n::{Catalogs, Locale, REGISTRY, keys},
    session, views,
};
use axum::{
    Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use http_body_util::BodyExt;
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use serde_json::{Value, json};
use std::{collections::HashMap, io::Read, time::Duration};
use subtle::ConstantTimeEq;

mod audit_log;
mod cases;
mod composer;
mod editor;
mod modules;
mod public_knowledge;
mod settings;
mod tags;
mod ticket_actions;
mod ticket_analytics;
mod ticket_gallery;
mod ticket_knowledge;
mod ticket_notifications;
mod ticket_settings;
mod tickets;
mod transcripts;

#[derive(Clone)]
struct App {
    config: Config,
    api: Api,
    catalogs: std::sync::Arc<Catalogs>,
    /// The requests being handled at once, so a flood cannot hold every connection to the bot API.
    busy: std::sync::Arc<tokio::sync::Semaphore>,
    nonces: std::sync::Arc<Nonces>,
    /// What the first page listed for each person lately.
    listings: std::sync::Arc<Listings>,
    asking: std::sync::Arc<tokio::sync::Semaphore>,
    sign_ins: std::sync::Arc<tokio::sync::Semaphore>,
    /// The sign-ins that came back from Discord: each does so once.
    states: std::sync::Arc<Nonces>,
}

/// Servers the first page listed per person, kept briefly so a reload does not ask the bot again.
/// Each server page checks access itself, so a stale entry only shows or hides a link for a minute.
#[derive(Default)]
struct Listings {
    made: std::sync::Mutex<HashMap<String, Listing>>,
    /// The (server, person) pairs where the person is no member, and when that was answered. The
    /// bot asks Discord each time for somebody it does not know, so it is not asked at every visit.
    absent: std::sync::Mutex<HashMap<(String, String), std::time::Instant>>,
}

/// When a listing was made, and the (id, name) of each server in it.
type Listing = (std::time::Instant, Vec<(String, String, bool)>);

const LISTING_AGE: Duration = Duration::from_mins(1);
const LISTING_PEOPLE: usize = 10_000;
const ABSENT_AGE: Duration = Duration::from_mins(5);
const ABSENT_PAIRS: usize = 100_000;

impl Listings {
    fn get(&self, actor: &str) -> Option<Vec<(String, String, bool)>> {
        let kept = self
            .made
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (at, list) = kept.get(actor)?;
        (at.elapsed() < LISTING_AGE).then(|| list.clone())
    }

    fn put(&self, actor: &str, list: Vec<(String, String, bool)>) {
        let mut kept = self
            .made
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if kept.len() >= LISTING_PEOPLE {
            kept.retain(|_, (at, _)| at.elapsed() < LISTING_AGE);
        }
        if kept.len() >= LISTING_PEOPLE {
            kept.clear();
        }
        kept.insert(actor.to_owned(), (std::time::Instant::now(), list));
    }

    fn is_absent(&self, guild: &str, actor: &str) -> bool {
        self.absent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&(guild.to_owned(), actor.to_owned()))
            .is_some_and(|at| at.elapsed() < ABSENT_AGE)
    }

    fn put_absent(&self, guild: &str, actor: &str) {
        let mut absent = self
            .absent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if absent.len() >= ABSENT_PAIRS {
            absent.retain(|_, at| at.elapsed() < ABSENT_AGE);
        }
        if absent.len() >= ABSENT_PAIRS {
            absent.clear();
        }
        absent.insert(
            (guild.to_owned(), actor.to_owned()),
            std::time::Instant::now(),
        );
    }
}

/// One-time tokens for forms: made, and used once. The ones used are remembered up to a bound.
#[derive(Default)]
struct Nonces {
    used: std::sync::Mutex<(
        std::collections::HashSet<String>,
        std::collections::VecDeque<String>,
    )>,
    made: std::sync::atomic::AtomicU64,
}

/// How many used tokens are remembered; a token older than that is not told from a new one.
const NONCES_REMEMBERED: usize = 4096;

impl Nonces {
    fn fresh(&self) -> String {
        use sha2::{Digest, Sha256};
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let count = self.made.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let digest = Sha256::digest(format!("{nanos}:{count}"));
        digest.iter().take(12).fold(String::new(), |mut out, byte| {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
            out
        })
    }

    /// Uses the token: `true` the first time, `false` after.
    fn take(&self, nonce: &str) -> bool {
        let mut used = self
            .used
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (set, order) = &mut *used;
        if !set.insert(nonce.to_owned()) {
            return false;
        }
        order.push_back(nonce.to_owned());
        while order.len() > NONCES_REMEMBERED {
            if let Some(old) = order.pop_front() {
                set.remove(&old);
            }
        }
        true
    }

    /// Lets a token be used once more: what it was used for may not have happened.
    fn give_back(&self, nonce: &str) {
        let mut used = self
            .used
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (set, order) = &mut *used;
        if set.remove(nonce) {
            order.retain(|kept| kept != nonce);
        }
    }
}

/// How many requests the dashboard handles at once; the others are turned away at once.
const MAX_IN_FLIGHT: usize = 128;
const INDEX_PARALLEL: usize = 8;
/// The servers asked about at once for the first pages of everybody together.
const INDEX_PARALLEL_ALL: usize = 16;
/// How long the first page waits for the servers; the ones not heard of by then are left out.
const INDEX_TIME: Duration = Duration::from_secs(12);
/// The sign-ins checked with Discord at once. Anybody can start one, so they have few places of
/// their own and cannot take those of the pages.
const SIGN_INS: usize = 8;
/// How long one request may take, the call to the bot API included.
const REQUEST_TIME: Duration = Duration::from_secs(30);

///
/// # Panics
/// Panics if the embedded locale registry is invalid.
#[allow(clippy::too_many_lines)]
pub fn router(config: Config) -> Router {
    let app = App {
        api: Api::new(&config),
        config,
        catalogs: std::sync::Arc::new(
            Catalogs::new(REGISTRY).unwrap_or_else(|e| panic!("invalid embedded catalogs: {e}")),
        ),
        busy: std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_IN_FLIGHT)),
        nonces: std::sync::Arc::new(Nonces::default()),
        listings: std::sync::Arc::new(Listings::default()),
        asking: std::sync::Arc::new(tokio::sync::Semaphore::new(INDEX_PARALLEL_ALL)),
        sign_ins: std::sync::Arc::new(tokio::sync::Semaphore::new(SIGN_INS)),
        states: std::sync::Arc::new(Nonces::default()),
    };
    Router::new()
        .route("/", get(index))
        .route("/login", get(login))
        .route("/auth/discord", get(discord))
        .route("/auth/callback", get(callback))
        .route("/logout", post(logout))
        .route("/g/{id}", get(guild))
        .route("/g/{id}/history", get(history_page))
        .route("/knowledge/{guild}", get(public_knowledge::list))
        .route("/knowledge/{guild}/{slug}", get(public_knowledge::article))
        .route("/g/{id}/cases", get(cases::list))
        .route("/g/{id}/cases/export", get(cases::export))
        .route("/g/{id}/cases/note", post(cases::add_note))
        .route("/g/{id}/tickets", get(tickets::list))
        .route(
            "/g/{id}/tickets/actions",
            post(ticket_actions::bulk_perform),
        )
        .route("/g/{id}/tickets/analytics", get(ticket_analytics::page))
        .route("/g/{id}/tickets/tags", get(tags::list))
        .route("/g/{id}/tickets/tags/actions", post(tags::action))
        .route("/g/{id}/tickets/audit-log", get(audit_log::page))
        .route("/g/{id}/transcripts", get(transcripts::page))
        .route("/g/{id}/transcripts/actions", post(transcripts::action))
        .route(
            "/g/{id}/transcripts/labels/actions",
            post(transcripts::label_action),
        )
        .route("/g/{id}/tickets/gallery", get(ticket_gallery::browse))
        .route(
            "/g/{id}/tickets/gallery/templates/{template_id}",
            get(ticket_gallery::detail),
        )
        .route(
            "/g/{id}/tickets/gallery/submissions",
            get(ticket_gallery::submissions),
        )
        .route(
            "/g/{id}/tickets/gallery/publish",
            get(ticket_gallery::publish).post(ticket_gallery::publish_post),
        )
        .route(
            "/g/{id}/tickets/gallery/import",
            post(ticket_gallery::import),
        )
        .route(
            "/g/{id}/tickets/gallery/submissions/actions",
            post(ticket_gallery::submission_action),
        )
        .route("/notifications", get(ticket_notifications::list))
        .route("/notifications/actions", post(ticket_notifications::action))
        .route(
            "/settings/notifications",
            get(ticket_notifications::settings),
        )
        .route(
            "/settings/notifications/actions",
            post(ticket_notifications::settings_action),
        )
        .route("/g/{id}/tickets/{channel_id}", get(tickets::one))
        .route(
            "/g/{id}/tickets/{channel_id}/actions",
            post(ticket_actions::perform),
        )
        .route(
            "/g/{id}/tickets/settings",
            get(ticket_settings::edit).post(ticket_settings::save),
        )
        .route(
            "/g/{id}/tickets/settings/blacklist",
            get(ticket_settings::blacklist),
        )
        .route(
            "/g/{id}/tickets/settings/blacklist/actions",
            post(ticket_settings::blacklist_action_route),
        )
        .route(
            "/g/{id}/tickets/settings/integrations/actions",
            post(ticket_settings::integration_secret_action_route),
        )
        .route(
            "/g/{id}/tickets/settings/integrations/orphans/delete",
            post(ticket_settings::integration_orphan_delete_route),
        )
        .route(
            "/g/{id}/tickets/settings/knowledge",
            get(ticket_knowledge::list),
        )
        .route(
            "/g/{id}/tickets/settings/knowledge/actions",
            post(ticket_knowledge::action),
        )
        .route(
            "/g/{id}/cases/{number}",
            get(cases::one).post(cases::change),
        )
        .route("/g/{id}/permissions", get(permissions_page))
        .route("/g/{id}/modules", get(modules::list))
        .route("/g/{id}/settings", get(settings::edit).post(settings::save))
        .route(
            "/g/{id}/compose",
            get(composer::send_page).post(composer::send_post),
        )
        .route(
            "/g/{id}/modules/{module}/compose/{field}",
            get(composer::setting_page).post(composer::setting_post),
        )
        .route(
            "/g/{id}/modules/{module}",
            get(modules::edit).post(modules::save),
        )
        .route("/g/{id}/modules/{module}/toggle", post(toggle))
        .route(
            "/g/{id}/features/{module}/{part}",
            post(editor::feature_switch),
        )
        .route(
            "/g/{id}/modules/{module}/{part}",
            get(modules::edit_part).post(modules::save_part),
        )
        .route(
            "/g/{id}/modules/{module}/{part}/{key}",
            get(editor::item).post(editor::item_save),
        )
        .route("/healthz", get(|| async { "ok" }))
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../assets/app.js"),
                )
            }),
        )
        .route(
            "/app.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../assets/app.css"),
                )
            }),
        )
        .layer(DefaultBodyLimit::max(262_144))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(262_144))
        .layer(tower_http::timeout::TimeoutLayer::with_status_code(
            StatusCode::GATEWAY_TIMEOUT,
            REQUEST_TIME,
        ))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}
fn lang<'a>(headers: &HeaderMap, app: &'a App) -> Locale<'a> {
    app.catalogs.negotiate(
        None,
        headers
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|v| v.to_str().ok()),
    )
}
pub(crate) fn cookie<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|s| s.trim().split_once('='))
        .find_map(|(k, v)| (k == key).then_some(v))
}
fn user(headers: &HeaderMap, app: &App) -> Option<String> {
    session::verify(
        cookie(headers, "session")?,
        &app.config.session_secret.0,
        session::now(),
    )
}
fn cookie_value(app: &App, key: &str, value: &str, age: u64) -> String {
    format!(
        "{key}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={age}{}",
        if app.config.redirect_uri.starts_with("https://") {
            "; Secure"
        } else {
            ""
        }
    )
}
fn set_cookie(mut response: Response, value: &str) -> Response {
    if let Ok(h) = HeaderValue::from_str(value) {
        response.headers_mut().append(header::SET_COOKIE, h);
    }
    response
}
fn own_origin(app: &App) -> Option<String> {
    let uri: axum::http::Uri = app.config.redirect_uri.parse().ok()?;
    Some(format!("{}://{}", uri.scheme_str()?, uri.authority()?))
}
fn csrf(headers: &HeaderMap, app: &App) -> bool {
    let Some(origin) = own_origin(app) else {
        return false;
    };
    if let Some(value) = headers.get(header::ORIGIN) {
        return value.to_str().is_ok_and(|v| v == origin);
    }
    headers
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<axum::http::Uri>().ok())
        .is_some_and(|u| {
            u.scheme_str()
                .zip(u.authority())
                .is_some_and(|(s, a)| format!("{s}://{a}") == origin)
        })
}
/// Whether the access lets a person read the cases (moderators and above), not only edit them.
fn may_view_cases(access: &Value) -> bool {
    matches!(
        access["level_name"].as_str(),
        Some("moderator" | "admin" | "owner")
    )
}

/// The pages that only show cases, which a moderator may open without the right to edit.
fn cases_read(method: &Method, path: &str) -> bool {
    if *method != Method::GET {
        return false;
    }
    let Some((_, rest)) = path.strip_prefix("/g/").and_then(|p| p.split_once('/')) else {
        return false;
    };
    rest == "cases"
        || rest == "cases/export"
        || rest
            .strip_prefix("cases/")
            .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

fn public_knowledge_read(method: &Method, path: &str) -> bool {
    if *method != Method::GET {
        return false;
    }
    let Some(path) = path.strip_prefix("/knowledge/") else {
        return false;
    };
    let mut segments = path.split('/');
    let Some(_guild) = segments.next().filter(|guild| session::snowflake(guild)) else {
        return false;
    };
    match (segments.next(), segments.next()) {
        (None, None) => true,
        (Some(slug), None) => {
            (1..=32).contains(&slug.len())
                && slug
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        }
        _ => false,
    }
}

fn tickets_read(method: &Method, path: &str) -> bool {
    if *method != Method::GET {
        return false;
    }
    let Some((_, rest)) = path.strip_prefix("/g/").and_then(|p| p.split_once('/')) else {
        return false;
    };
    rest == "tickets"
        || rest
            .strip_prefix("tickets/")
            .is_some_and(session::snowflake)
}

fn ticket_action_post(method: &Method, path: &str) -> bool {
    if *method != Method::POST {
        return false;
    }
    let Some((_, rest)) = path
        .strip_prefix("/g/")
        .and_then(|path| path.split_once('/'))
    else {
        return false;
    };
    if matches!(
        rest,
        "tickets/actions"
            | "tickets/settings/blacklist/actions"
            | "tickets/settings/integrations/actions"
            | "tickets/tags/actions"
            | "transcripts/actions"
            | "transcripts/labels/actions"
            | "tickets/gallery/publish"
            | "tickets/gallery/import"
            | "tickets/gallery/submissions/actions"
    ) {
        return true;
    }
    let Some(ticket) = rest.strip_prefix("tickets/") else {
        return false;
    };
    let Some((channel, action)) = ticket.split_once('/') else {
        return false;
    };
    action == "actions" && session::snowflake(channel)
}

fn ticket_gallery_read(method: &Method, path: &str) -> bool {
    if *method != Method::GET {
        return false;
    }
    let Some((_, rest)) = path
        .strip_prefix("/g/")
        .and_then(|path| path.split_once('/'))
    else {
        return false;
    };
    matches!(
        rest,
        "tickets/gallery" | "tickets/gallery/submissions" | "tickets/gallery/publish"
    ) || rest
        .strip_prefix("tickets/gallery/templates/")
        .is_some_and(|id| !id.contains('/') && id.parse::<i64>().is_ok_and(|id| id > 0))
}

fn transcripts_read(method: &Method, path: &str) -> bool {
    if *method != Method::GET {
        return false;
    }
    path.strip_prefix("/g/")
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(_, rest)| rest == "transcripts")
}

fn ticket_tags_read(method: &Method, path: &str) -> bool {
    if *method != Method::GET {
        return false;
    }
    path.strip_prefix("/g/")
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(_, rest)| rest == "tickets/tags")
}

fn ticket_audit_read(method: &Method, path: &str) -> bool {
    if *method != Method::GET {
        return false;
    }
    path.strip_prefix("/g/")
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(_, rest)| rest == "tickets/audit-log")
}

fn ticket_analytics_read(method: &Method, path: &str) -> bool {
    if *method != Method::GET {
        return false;
    }
    path.strip_prefix("/g/")
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(_, rest)| rest == "tickets/analytics")
}

fn ticket_blacklist_read(method: &Method, path: &str) -> bool {
    if *method != Method::GET {
        return false;
    }
    path.strip_prefix("/g/")
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(_, rest)| rest == "tickets/settings/blacklist")
}

#[allow(clippy::too_many_lines)]
async fn guard(State(app): State<App>, request: Request, next: Next) -> Response {
    // The health check is not held back by a busy dashboard.
    let _place = if request.uri().path() == "/healthz" {
        None
    } else if let Ok(permit) = std::sync::Arc::clone(&app.busy).try_acquire_owned() {
        Some(permit)
    } else {
        return busy();
    };
    let request_headers = request.headers().clone();
    let path = request.uri().path();
    let read_cases = cases_read(request.method(), path);
    let read_tickets = tickets_read(request.method(), path);
    let ticket_action = ticket_action_post(request.method(), path);
    let blacklist_page = ticket_blacklist_read(request.method(), path);
    let analytics_read = ticket_analytics_read(request.method(), path);
    let tags_read = ticket_tags_read(request.method(), path);
    let transcripts_read = transcripts_read(request.method(), path);
    let gallery_read = ticket_gallery_read(request.method(), path);
    let audit_read = ticket_audit_read(request.method(), path);
    let language = lang(request.headers(), &app);
    let public = matches!(path, "/login" | "/app.css" | "/app.js" | "/healthz")
        || path.starts_with("/auth/")
        || public_knowledge_read(request.method(), path);
    let mut response = if request.method() == Method::POST && !csrf(request.headers(), &app) {
        error_page(
            StatusCode::FORBIDDEN,
            language,
            keys::DENIED,
            &request_headers,
        )
    } else if !public && user(request.headers(), &app).is_none() {
        Redirect::to("/login").into_response()
    } else if let Some(id) = path.strip_prefix("/g/").and_then(|p| p.split('/').next()) {
        if !session::snowflake(id) {
            error_page(
                StatusCode::BAD_REQUEST,
                language,
                keys::INVALID,
                &request_headers,
            )
        } else if let Some(actor) = user(request.headers(), &app) {
            match app.api.access(id, &actor).await {
                Ok((access, _))
                    if access["allowed"] == true
                        || (read_cases && may_view_cases(&access))
                        || read_tickets
                        || ticket_action
                        || blacklist_page
                        || analytics_read
                        || tags_read
                        || audit_read
                        || transcripts_read
                        || gallery_read =>
                {
                    run(next, request).await
                }
                Ok(_) => error_page(
                    StatusCode::FORBIDDEN,
                    language,
                    keys::DENIED,
                    &request_headers,
                ),
                Err(e) => api_error(&e, language, &request_headers),
            }
        } else {
            Redirect::to("/login").into_response()
        }
    } else {
        run(next, request).await
    };
    if response.status().is_client_error()
        && response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/plain"))
    {
        response = error_page(response.status(), language, keys::INVALID, &request_headers);
    }
    let h = response.headers_mut();
    h.insert(
        header::CONTENT_LANGUAGE,
        HeaderValue::from_str(language.tag()).unwrap_or_else(|_| HeaderValue::from_static("ja")),
    );
    h.insert(
        header::VARY,
        HeaderValue::from_static("Accept-Language, Cookie"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    h.entry(header::CONTENT_SECURITY_POLICY)
        .or_insert_with(|| content_security_policy("https: data:"));
    response
}
fn busy() -> Response {
    let mut busy = (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response();
    busy.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    busy
}
pub(crate) fn content_security_policy(img_src: &str) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "default-src 'none'; style-src 'self'; script-src 'self'; connect-src 'self'; img-src {img_src}; form-action 'self'; base-uri 'none'; frame-ancestors 'none'"
    ))
    .unwrap_or_else(|_| HeaderValue::from_static("default-src 'none'"))
}
async fn run(next: Next, request: Request) -> Response {
    let time = if ticket_actions::is_bulk(request.uri().path()) {
        ticket_actions::BULK_TIME
    } else {
        Duration::from_secs(15)
    };
    tokio::time::timeout(time, next.run(request))
        .await
        .unwrap_or_else(|_| StatusCode::GATEWAY_TIMEOUT.into_response())
}
#[cfg(test)]
fn page(language: Locale<'_>, headers: &HeaderMap, content: &str) -> Response {
    Html(views::page(language, headers, content)).into_response()
}
fn error_page(
    status: StatusCode,
    language: Locale<'_>,
    key: &str,
    headers: &HeaderMap,
) -> Response {
    (
        status,
        Html(views::error(language, headers, &language.text(key))),
    )
        .into_response()
}
fn api_error(error: &ApiError, language: Locale<'_>, headers: &HeaderMap) -> Response {
    let key = match error.status {
        StatusCode::FORBIDDEN => keys::DENIED,
        StatusCode::NOT_FOUND => keys::NOTFOUND,
        StatusCode::SERVICE_UNAVAILABLE => keys::UNAVAILABLE,
        StatusCode::PRECONDITION_FAILED => keys::CONFLICT,
        _ => keys::INVALID,
    };
    error_page(error.status, language, key, headers)
}
async fn login(State(app): State<App>, headers: HeaderMap) -> Response {
    if user(&headers, &app).is_some() {
        return Redirect::to("/").into_response();
    }
    // There is no login page: a development build with a configured user signs in at once,
    // everything else goes to Discord.
    if cfg!(debug_assertions)
        && let Some(id) = &app.config.dev_user
    {
        return set_cookie(
            Redirect::to("/").into_response(),
            &cookie_value(
                &app,
                "session",
                &session::sign(id, &app.config.session_secret.0, session::now()),
                session::AGE,
            ),
        );
    }
    Redirect::to("/auth/discord").into_response()
}
async fn discord(State(app): State<App>, headers: HeaderMap) -> Response {
    let mut bytes = [0_u8; 32];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_err()
    {
        return error_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            lang(&headers, &app),
            keys::OAUTH,
            &headers,
        );
    }
    let state = session::sign_state(
        &URL_SAFE_NO_PAD.encode(bytes),
        &app.config.session_secret.0,
        session::now(),
    );
    let query = serde_urlencoded::to_string([
        ("client_id", app.config.client_id.as_str()),
        ("redirect_uri", app.config.redirect_uri.as_str()),
        ("response_type", "code"),
        ("scope", "identify"),
        ("state", state.as_str()),
    ])
    .unwrap_or_default();
    let response = (
        StatusCode::FOUND,
        [(
            header::LOCATION,
            format!("https://discord.com/oauth2/authorize?{query}"),
        )],
    )
        .into_response();
    set_cookie(
        response,
        &cookie_value(&app, "oauth_state", &state, session::STATE_AGE),
    )
}
async fn callback(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let l = lang(&headers, &app);
    let state = query.get("state").map_or("", String::as_str);
    let expected = cookie(&headers, "oauth_state").unwrap_or("");
    let failure = || {
        set_cookie(
            error_page(StatusCode::BAD_REQUEST, l, keys::OAUTH, &headers),
            &cookie_value(&app, "oauth_state", "", 0),
        )
    };
    if expected.is_empty()
        || state.len() != expected.len()
        || !bool::from(state.as_bytes().ct_eq(expected.as_bytes()))
    {
        return failure();
    }
    let Some(token) = session::verify_state(state, &app.config.session_secret.0, session::now())
    else {
        return failure();
    };
    let Some(code) = query.get("code") else {
        return failure();
    };
    let Ok(_place) = app.sign_ins.try_acquire() else {
        return busy();
    };
    if !app.states.take(token) {
        return failure();
    }
    let form = serde_urlencoded::to_string([
        ("client_id", app.config.client_id.as_str()),
        ("client_secret", app.config.client_secret.0.as_str()),
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", app.config.redirect_uri.as_str()),
    ])
    .unwrap_or_default();
    let connector = HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .build();
    let client: Client<_, Body> = Client::builder(TokioExecutor::new()).build(connector);
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        discord_user(&client, &app.config.discord_api, form),
    )
    .await
    .unwrap_or(Err("Discord did not answer in time".to_owned()));
    let id = match result {
        Ok(id) => id,
        Err(why) => {
            tracing::warn!(why, "a sign-in failed");
            return failure();
        }
    };
    let response = set_cookie(
        Redirect::to("/").into_response(),
        &cookie_value(&app, "oauth_state", "", 0),
    );
    set_cookie(
        response,
        &cookie_value(
            &app,
            "session",
            &session::sign(&id, &app.config.session_secret.0, session::now()),
            session::AGE,
        ),
    )
}
/// Exchanges the code of a sign-in and asks Discord whose it is. The error says which step failed;
/// it holds nothing of the code, the secret or the token.
async fn discord_user(
    client: &Client<hyper_rustls::HttpsConnector<HttpConnector>, Body>,
    discord: &str,
    form: String,
) -> Result<String, String> {
    let ask = async |request: Result<axum::http::Request<Body>, axum::http::Error>, step: &str| {
        let request = request.map_err(|_| format!("the request for {step} could not be made"))?;
        let answer = client
            .request(request)
            .await
            .map_err(|error| format!("Discord could not be reached for {step}: {error}"))?;
        let status = answer.status();
        if !status.is_success() {
            return Err(format!("Discord answered {status} for {step}"));
        }
        let body = answer
            .into_body()
            .collect()
            .await
            .map_err(|error| format!("the answer for {step} broke off: {error}"))?
            .to_bytes();
        serde_json::from_slice::<Value>(&body)
            .map_err(|_| format!("the answer for {step} is not JSON"))
    };
    let token = ask(
        axum::http::Request::builder()
            .method(Method::POST)
            .uri(format!("{discord}/oauth2/token"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form)),
        "the token",
    )
    .await?;
    let token = token["access_token"]
        .as_str()
        .ok_or("Discord gave no token")?;
    let person = ask(
        axum::http::Request::builder()
            .uri(format!("{discord}/users/@me"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty()),
        "the user",
    )
    .await?;
    person["id"]
        .as_str()
        .filter(|id| session::snowflake(id))
        .map(str::to_owned)
        .ok_or_else(|| "Discord gave no user".to_owned())
}
async fn logout(State(app): State<App>) -> Response {
    set_cookie(
        Redirect::to("/login").into_response(),
        &cookie_value(&app, "session", "", 0),
    )
}
async fn index(State(app): State<App>, headers: HeaderMap) -> Response {
    let l = lang(&headers, &app);
    let Some(actor) = user(&headers, &app) else {
        return Redirect::to("/login").into_response();
    };
    if let Some(allowed) = app.listings.get(&actor) {
        return servers_page(l, &headers, &allowed, false);
    }
    let (guilds, _) = match app.api.guilds().await {
        Ok(v) => v,
        Err(e) => return api_error(&e, l, &headers),
    };
    // The servers are asked together, a few at a time, not one after the other: a bot in many
    // servers does not make the first page wait for each of them in turn.
    let places = std::sync::Arc::new(tokio::sync::Semaphore::new(INDEX_PARALLEL));
    let mut asking = tokio::task::JoinSet::new();
    for (order, guild) in guilds.as_array().into_iter().flatten().enumerate() {
        let Some(id) = guild["id"].as_str().filter(|s| session::snowflake(s)) else {
            continue;
        };
        if app.listings.is_absent(id, &actor) {
            continue;
        }
        let name = guild["name"].as_str().unwrap_or(id).to_owned();
        let (id, app, actor, places) = (
            id.to_owned(),
            app.clone(),
            actor.clone(),
            std::sync::Arc::clone(&places),
        );
        asking.spawn(async move {
            let _place = places.acquire_owned().await.ok();
            let _shared = app.asking.acquire().await.ok();
            let answer = app.api.access(&id, &actor).await;
            (order, id, name, answer)
        });
    }
    let mut found = Vec::new();
    // A server that cannot be asked about now does not keep the others from being shown.
    let mut partial = false;
    let mut failed = None;
    let until = tokio::time::Instant::now() + INDEX_TIME;
    loop {
        let done = match tokio::time::timeout_at(until, asking.join_next()).await {
            Ok(None) => break,
            Ok(Some(Ok(done))) => done,
            Ok(Some(Err(_))) => {
                partial = true;
                continue;
            }
            Err(_) => {
                partial = true;
                break;
            }
        };
        let (order, id, name, answer) = done;
        match answer {
            Ok((access, _)) if access["allowed"] == true || may_view_cases(&access) => {
                let editable = access["allowed"] == true;
                found.push((order, id, name, editable));
            }
            Ok((access, _)) => {
                if access["reason"] == "not_member" {
                    app.listings.put_absent(&id, &actor);
                }
            }
            // The bot left that server since it was listed.
            Err(error) if error.status == StatusCode::NOT_FOUND => {}
            Err(error) => {
                partial = true;
                failed.get_or_insert(error);
            }
        }
    }
    if let Some(error) = failed.filter(|_| found.is_empty()) {
        return api_error(&error, l, &headers);
    }
    found.sort_by_key(|(order, _, _, _)| *order);
    let allowed: Vec<(String, String, bool)> = found
        .into_iter()
        .map(|(_, id, name, editable)| (id, name, editable))
        .collect();
    if !partial {
        app.listings.put(&actor, allowed.clone());
    }
    servers_page(l, &headers, &allowed, partial)
}
fn servers_page(
    l: Locale<'_>,
    headers: &HeaderMap,
    allowed: &[(String, String, bool)],
    partial: bool,
) -> Response {
    if let ([(id, _, editable)], false) = (allowed, partial) {
        return Redirect::to(&views::server_page(id, *editable)).into_response();
    }
    Html(views::servers(l, headers, allowed, partial)).into_response()
}
fn module_names(schema: &Value) -> serde_json::Map<String, Value> {
    let modules = &schema["properties"]["modules"];
    modules["properties"]
        .as_object()
        .or_else(|| {
            modules["anyOf"]
                .as_array()
                .and_then(|a| a.iter().find_map(|v| v["properties"].as_object()))
        })
        .cloned()
        .unwrap_or_default()
}
async fn guild(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let days = query
        .get("days")
        .and_then(|v| v.parse::<u8>().ok())
        .filter(|n| [7, 14, 30].contains(n))
        .unwrap_or(7);
    let l = lang(&headers, &app);
    let (guilds, stats) = tokio::join!(app.api.guilds(), app.api.stats(&id, days));
    let guilds = match guilds {
        Ok((v, _)) => v,
        Err(e) => return api_error(&e, l, &headers),
    };
    let name = guild_name(&guilds, &id);
    Html(views::overview(
        l,
        &headers,
        &id,
        name,
        days,
        stats.ok().map(|v| v.0).as_ref(),
    ))
    .into_response()
}
fn guild_name<'a>(guilds: &'a Value, id: &'a str) -> &'a str {
    guilds
        .as_array()
        .and_then(|a| a.iter().find(|g| g["id"] == id))
        .and_then(|g| g["name"].as_str())
        .unwrap_or(id)
}
async fn history_page(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let l = lang(&headers, &app);
    // The page older than this revision; a value that is not a number is the first page.
    let before = query
        .get("before")
        .and_then(|before| before.parse::<i64>().ok());
    let (guilds, history) = tokio::join!(app.api.guilds(), app.api.history(&id, before));
    match (guilds, history) {
        (Ok((g, _)), Ok((h, _))) => {
            Html(views::history(l, &headers, &id, guild_name(&g, &id), &h)).into_response()
        }
        (Err(e), _) | (_, Err(e)) => api_error(&e, l, &headers),
    }
}
async fn permissions_page(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let l = lang(&headers, &app);
    let (guilds, effective, directory) = tokio::join!(
        app.api.guilds(),
        app.api.effective(&id),
        app.api.directory(&id)
    );
    match (guilds, effective, directory) {
        (Ok((g, _)), Ok((e, _)), Ok((d, _))) => Html(views::permissions(
            l,
            &headers,
            &id,
            guild_name(&g, &id),
            &e,
            &d,
        ))
        .into_response(),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => api_error(&e, l, &headers),
    }
}
pub(crate) fn valid_module(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}
async fn toggle(
    State(app): State<App>,
    Path((id, module)): Path<(String, String)>,
    headers: HeaderMap,
    axum::Form(form): axum::Form<HashMap<String, String>>,
) -> Response {
    let l = lang(&headers, &app);
    let Some(actor) = user(&headers, &app) else {
        return Redirect::to("/login").into_response();
    };
    let Some(enabled) = form.get("enabled").and_then(|s| match s.as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }) else {
        return error_page(StatusCode::BAD_REQUEST, l, keys::INVALID, &headers);
    };
    if !valid_module(&module) {
        return error_page(StatusCode::BAD_REQUEST, l, keys::INVALID, &headers);
    }
    let schema = match app.api.schema(l.bot_language()).await {
        Ok((v, _)) => v,
        Err(e) => return api_error(&e, l, &headers),
    };
    if !module_names(&schema).contains_key(&module) {
        return error_page(StatusCode::BAD_REQUEST, l, keys::INVALID, &headers);
    }
    for attempt in 0..2 {
        let (mut config, etag) = match app.api.config(&id).await {
            Ok(v) => v,
            Err(e) => return api_error(&e, l, &headers),
        };
        let Some(etag) = etag else {
            return error_page(StatusCode::BAD_GATEWAY, l, keys::INVALID, &headers);
        };
        if !config.is_object() {
            return error_page(StatusCode::BAD_GATEWAY, l, keys::INVALID, &headers);
        }
        if config["modules"].is_null() {
            config["modules"] = json!({});
        }
        if !config["modules"].is_object() {
            return error_page(StatusCode::BAD_GATEWAY, l, keys::INVALID, &headers);
        }
        if config["modules"][&module].is_null() {
            config["modules"][&module] = json!({});
        }
        if !config["modules"][&module].is_object() {
            return error_page(StatusCode::BAD_GATEWAY, l, keys::INVALID, &headers);
        }
        config["modules"][&module]["enabled"] = json!(enabled);
        match app.api.put_config(&id, config, &etag, &actor).await {
            Ok(_) => {
                return Redirect::to(&modules::return_path(&app, &headers, &id)).into_response();
            }
            Err(e) if e.status == StatusCode::PRECONDITION_FAILED && attempt == 0 => {}
            Err(e) if e.status == StatusCode::UNPROCESSABLE_ENTITY => {
                let text = std::iter::once(e.message)
                    .chain(e.issues.into_iter().map(|i| i.message))
                    .map(|s| escape(&s))
                    .collect::<Vec<_>>()
                    .join(": ");
                return (e.status, Html(views::error(l, &headers, &text))).into_response();
            }
            Err(e) => return api_error(&e, l, &headers),
        }
    }
    error_page(StatusCode::PRECONDITION_FAILED, l, keys::CONFLICT, &headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Definition;

    #[tokio::test]
    async fn rtl_page_uses_locale_direction() {
        let catalogs = Catalogs::new(&[
            REGISTRY[0],
            Definition {
                tag: "ar",
                name: "العربية",
                dir: "rtl",
                source: "title = عربي",
            },
        ])
        .unwrap();
        let response = page(catalogs.locale("ar"), &HeaderMap::new(), "");
        let body = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("<html lang=\"ar\" dir=\"rtl\""));
    }
}
