//! What a person sees when the bot or Discord does not answer as hoped.

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use closure_dashboard::{
    config::{Config, Secret},
    router, session,
};
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tower::ServiceExt;

/// The bot (and Discord) these tests talk to: how it answers, and what it was asked.
#[derive(Default)]
struct Bot {
    broken: Vec<&'static str>,
    outsider: bool,
    action_time: Duration,
    message_status: Option<StatusCode>,
    asked: Vec<String>,
    keys: Vec<String>,
}

fn json(status: StatusCode, body: &serde_json::Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

async fn answer(bot: Arc<Mutex<Bot>>, request: Request) -> Response {
    let path = request.uri().path().to_owned();
    bot.lock().unwrap().asked.push(path.clone());
    if path == "/v1/guilds" {
        return json(
            StatusCode::OK,
            &json!([
                {"id": "42", "name": "First"},
                {"id": "43", "name": "Second"},
                {"id": "44", "name": "Third"},
            ]),
        );
    }
    if let Some(guild) = path
        .strip_prefix("/v1/guilds/")
        .and_then(|rest| rest.strip_suffix("/access/123"))
    {
        let bot = bot.lock().unwrap();
        if bot.broken.contains(&guild) {
            return json(StatusCode::SERVICE_UNAVAILABLE, &json!({"error": {}}));
        }
        if bot.outsider {
            return json(
                StatusCode::OK,
                &json!({"allowed": false, "level_name": "none", "reason": "not_member"}),
            );
        }
        return json(
            StatusCode::OK,
            &json!({"allowed": true, "level_name": "owner", "reason": "owner"}),
        );
    }
    if path.contains("/ticket-actions/") {
        let time = bot.lock().unwrap().action_time;
        tokio::time::sleep(time).await;
        return json(StatusCode::OK, &json!({"ok": true}));
    }
    if path.ends_with("/messages") {
        let mut bot = bot.lock().unwrap();
        if let Some(key) = request.headers().get("idempotency-key") {
            bot.keys.push(key.to_str().unwrap().to_owned());
        }
        let status = bot.message_status.unwrap_or(StatusCode::OK);
        return json(
            status,
            &json!({"error": {}, "url": "https://discord.com/x"}),
        );
    }
    if path == "/oauth2/token" {
        return json(StatusCode::OK, &json!({"access_token": "t"}));
    }
    if path == "/users/@me" {
        return json(StatusCode::OK, &json!({"id": "123"}));
    }
    json(
        StatusCode::OK,
        &json!({"channels": [{"id": "7", "name": "c", "kind": "text"}], "roles": [], "posts": []}),
    )
}

async fn setup(bot: Bot) -> (Router, Arc<Mutex<Bot>>) {
    let bot = Arc::new(Mutex::new(bot));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let shared = Arc::clone(&bot);
    tokio::spawn(async move {
        let app = Router::new().fallback(any(move |request: Request| {
            answer(Arc::clone(&shared), request)
        }));
        axum::serve(listener, app).await.unwrap();
    });
    let config = Config {
        api_url: format!("http://{address}"),
        admin_token: Secret("token".into()),
        session_secret: Secret(SECRET.into()),
        client_id: "client".into(),
        client_secret: Secret("secret".into()),
        redirect_uri: "http://localhost/auth/callback".into(),
        bind: "127.0.0.1:0".into(),
        dev_user: None,
        discord_api: format!("http://{address}"),
    };
    (router(config), bot)
}

const SECRET: &str = "01234567890123456789012345678901";

async fn send(app: &Router, method: Method, path: &str, body: String) -> (StatusCode, String) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::ORIGIN, "http://localhost")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(
            header::COOKIE,
            format!("session={}", session::sign("123", SECRET, session::now())),
        )
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn one_server_that_cannot_be_checked_does_not_hide_the_others() {
    let (app, bot) = setup(Bot {
        broken: vec!["43"],
        ..Bot::default()
    })
    .await;
    let (status, html) = send(&app, Method::GET, "/", String::new()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("First") && html.contains("Third"), "{html}");
    assert!(!html.contains("Second"));
    assert!(html.contains("role=\"status\""), "it says some are missing");
    // What was incomplete is not kept: the next visit asks again and shows them all.
    bot.lock().unwrap().broken.clear();
    let (_, html) = send(&app, Method::GET, "/", String::new()).await;
    assert!(html.contains("Second") && !html.contains("role=\"status\""));
}

#[tokio::test]
async fn when_no_server_can_be_checked_the_page_is_an_error() {
    let (app, _) = setup(Bot {
        broken: vec!["42", "43", "44"],
        ..Bot::default()
    })
    .await;
    let (status, _) = send(&app, Method::GET, "/", String::new()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn who_is_in_no_server_is_not_looked_up_at_every_visit() {
    let (app, bot) = setup(Bot {
        outsider: true,
        broken: vec!["44"],
        ..Bot::default()
    })
    .await;
    for _ in 0..3 {
        send(&app, Method::GET, "/", String::new()).await;
    }
    let asked = |guild: &str| {
        let path = format!("/v1/guilds/{guild}/access/123");
        let bot = bot.lock().unwrap();
        bot.asked.iter().filter(|asked| **asked == path).count()
    };
    assert_eq!((asked("42"), asked("43")), (1, 1));
    assert_eq!(asked("44"), 3, "no answer is not kept");
}

#[tokio::test(start_paused = true)]
async fn a_page_of_slow_actions_says_what_became_of_every_ticket() {
    let (app, bot) = setup(Bot {
        action_time: Duration::from_secs(4),
        ..Bot::default()
    })
    .await;
    let mut form = "state=open&action=ticket.close".to_owned();
    for n in 1..=50 {
        use std::fmt::Write as _;
        let _ = write!(form, "&ticket_{}=1%3Ak{n}%3A{n}", 1000 + n);
    }
    let (status, html) = send(&app, Method::POST, "/g/42/tickets/actions", form).await;
    assert_eq!(status, StatusCode::OK);
    let done = bot
        .lock()
        .unwrap()
        .asked
        .iter()
        .filter(|path| path.contains("/ticket-actions/"))
        .count();
    assert!((5..50).contains(&done), "{done}");
    let rows = |text: &str| html.matches(&format!("<td>{text}</td>")).count();
    assert_eq!(rows("成功"), done);
    assert_eq!(rows("時間切れで未処理"), 50 - done);
}

fn nonce(html: &str) -> &str {
    html.split("name=\"nonce\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap()
}

#[tokio::test]
async fn a_message_nobody_knows_the_fate_of_is_sent_again_under_the_same_key() {
    let (app, bot) = setup(Bot {
        message_status: Some(StatusCode::SERVICE_UNAVAILABLE),
        ..Bot::default()
    })
    .await;
    let form = "op=send&channel=7&c=hi&nonce=abc123";
    let (_, html) = send(&app, Method::POST, "/g/42/compose", form.into()).await;
    assert_eq!(nonce(&html), "abc123");
    let (_, html) = send(&app, Method::POST, "/g/42/compose", form.into()).await;
    assert_eq!(nonce(&html), "abc123");
    bot.lock().unwrap().message_status = None;
    let (_, html) = send(&app, Method::POST, "/g/42/compose", form.into()).await;
    assert_ne!(nonce(&html), "abc123", "it was sent: the next is a new one");
    assert_eq!(bot.lock().unwrap().keys, ["abc123", "abc123", "abc123"]);
    // The form that was sent is not sent once more.
    send(&app, Method::POST, "/g/42/compose", form.into()).await;
    assert_eq!(bot.lock().unwrap().keys.len(), 3);
}

#[tokio::test]
async fn a_refused_message_gets_a_new_key() {
    let (app, _) = setup(Bot {
        message_status: Some(StatusCode::FORBIDDEN),
        ..Bot::default()
    })
    .await;
    let form = "op=send&channel=7&c=hi&nonce=abc123";
    let (_, html) = send(&app, Method::POST, "/g/42/compose", form.into()).await;
    assert_ne!(nonce(&html), "abc123");
}

async fn come_back(app: &Router, state: &str) -> StatusCode {
    let request = Request::builder()
        .uri(format!("/auth/callback?state={state}&code=c"))
        .header(header::COOKIE, format!("oauth_state={state}"))
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(request).await.unwrap().status()
}

#[tokio::test]
async fn discord_is_asked_only_for_a_sign_in_that_was_started_here_and_only_once() {
    let (app, bot) = setup(Bot::default()).await;
    let made_up = come_back(&app, "x").await;
    assert_eq!(made_up, StatusCode::BAD_REQUEST);
    let old = session::sign_state("abc", SECRET, session::now() - session::STATE_AGE);
    assert_eq!(come_back(&app, &old).await, StatusCode::BAD_REQUEST);
    assert!(bot.lock().unwrap().asked.is_empty());

    let state = session::sign_state("abc", SECRET, session::now());
    assert_eq!(come_back(&app, &state).await, StatusCode::SEE_OTHER);
    assert_eq!(come_back(&app, &state).await, StatusCode::BAD_REQUEST);
    let asked = &bot.lock().unwrap().asked;
    let exchanges = asked.iter().filter(|path| *path == "/oauth2/token").count();
    assert_eq!(exchanges, 1);
}
