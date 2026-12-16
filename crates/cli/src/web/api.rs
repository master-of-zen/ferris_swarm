use std::{collections::BTreeMap, fs};

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{MethodRouter, get, post},
};
use ferris_swarm_domain::{CapabilitiesResponse, Codec, PixelFormat};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{
    Api, App, Problem, files,
    jobs::{Action, Job, Status, save_json, settings_message},
    workers,
};

const INDEX: &str = include_str!("index.html");
const CSS: &str = include_str!("app.css");
const ICON: &str = include_str!("app.svg");

fn script(source: &'static str) -> MethodRouter<App> {
    get(move || async move {
        (
            [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
            source,
        )
    })
}

fn font(bytes: &'static [u8]) -> MethodRouter<App> {
    get(move || async move { ([(header::CONTENT_TYPE, "font/woff2")], bytes) })
}

pub fn router(app: &App) -> Router {
    let api = Router::new()
        .route("/state", get(snapshot))
        .route("/jobs/check", post(files::check))
        .route(
            "/jobs",
            post(files::upload).layer(DefaultBodyLimit::disable()),
        )
        .route("/jobs/{id}", post(action).delete(remove))
        .route("/queue", post(set_limit))
        .route("/cpu-slots", post(workers::set_cpu_slots))
        .route("/workers", get(workers::list).post(workers::add))
        .route("/workers/saved", get(workers::saved))
        .route("/workers/forget", post(workers::forget))
        .route("/workers/name", post(workers::rename))
        .route("/share", post(workers::start).delete(workers::stop))
        .route("/share/code", post(workers::code))
        .route("/quit", post(quit))
        .route_layer(middleware::from_fn_with_state(app.clone(), authorize));

    Router::new()
        .route("/", get(|| async { Html(INDEX) }))
        .route("/app.js", script(include_str!("app.js")))
        .route("/ui.js", script(include_str!("ui.js")))
        .route("/views.js", script(include_str!("views.js")))
        .route("/forms.js", script(include_str!("forms.js")))
        .route(
            "/app.css",
            get(|| async { ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], CSS) }),
        )
        .route(
            "/app.svg",
            get(|| async { ([(header::CONTENT_TYPE, "image/svg+xml")], ICON) }),
        )
        .route(
            "/fonts/regular.woff2",
            font(include_bytes!("fonts/regular.woff2")),
        )
        .route(
            "/fonts/medium.woff2",
            font(include_bytes!("fonts/medium.woff2")),
        )
        .route(
            "/fonts/bold.woff2",
            font(include_bytes!("fonts/bold.woff2")),
        )
        .route(
            "/fonts/OFL.txt",
            get(|| async { include_str!("fonts/OFL.txt") }),
        )
        .nest("/api", api)
        .route("/download/{id}", post(files::download))
        .layer(DefaultBodyLimit::max(32 * 1024))
        .layer(middleware::from_fn_with_state(app.clone(), boundary))
        .with_state(app.clone())
}

async fn authorize(State(app): State<App>, req: Request<Body>, next: Next) -> Response {
    if req
        .headers()
        .get("x-ferris-session")
        .is_none_or(|key| key.as_bytes() != app.session.as_bytes())
    {
        return Problem::denied().into_response();
    }
    next.run(req).await
}

async fn boundary(State(app): State<App>, req: Request<Body>, next: Next) -> Response {
    let headers = req.headers();
    if headers
        .get(header::HOST)
        .is_none_or(|host| host.as_bytes() != app.authority.as_bytes())
        || headers.get(header::ORIGIN).is_some_and(|origin| {
            origin.as_bytes() != format!("http://{}", app.authority).as_bytes()
        })
        || (req.method() != Method::GET
            && headers
                .get("sec-fetch-site")
                .is_some_and(|site| site != "same-origin"))
    {
        return Problem::denied().into_response();
    }
    let download = req.uri().path().starts_with("/download/");
    let mut response = tokio::select! {
        biased;
        result = next.run(req) => result,
        () = app.cancel.cancelled() => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    // Only the download response can be framed, and only by this dashboard.
    // An error stays inside the tab without replacing its queue or file inputs.
    let policy = if download {
        "default-src 'none'; base-uri 'none'; frame-ancestors 'self'"
    } else {
        "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self'; img-src 'self' blob:; media-src blob:; connect-src 'self'; base-uri 'none'; frame-src 'self'; frame-ancestors 'none'; form-action 'self'"
    };
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(policy),
    );
    headers.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    response
}

// Serialize settings directly. A serde_json::Value intermediate widens f32
// quality values (19.8 becomes 19.799999237...), breaking the form's 0.1 step.
#[derive(Serialize)]
struct Snapshot {
    version: &'static str,
    jobs: Vec<Job>,
    limit: usize,
    share: Option<Value>,
    worker_issues: BTreeMap<Uuid, &'static str>,
    names: BTreeMap<String, String>,
    local: Option<CapabilitiesResponse>,
    error: Option<String>,
    mdns: bool,
    defaults: Defaults,
}

#[derive(Serialize)]
struct Defaults {
    codec: Codec,
    crf: f32,
    preset: u8,
    pixel_format: Option<PixelFormat>,
}

async fn snapshot(State(app): State<App>) -> Json<Snapshot> {
    let share = app
        .sharing
        .lock()
        .await
        .as_ref()
        .map(workers::Sharing::status);
    let (jobs, limit) = {
        let queue = app.queue.lock().unwrap();
        (queue.jobs.clone(), queue.limit)
    };
    let media = &app.config.media;
    let worker_issues =
        workers::pairing_issues(&app, jobs.iter().filter(|job| job.status.startable()));
    Json(Snapshot {
        version: env!("CARGO_PKG_VERSION"),
        jobs,
        limit,
        share,
        worker_issues,
        names: app.names.lock().unwrap().clone(),
        local: app.local().map(|e| e.capabilities()),
        error: app.local_error.clone(),
        mdns: app.config.client.mdns,
        defaults: Defaults {
            codec: media.codec,
            crf: media.crf,
            preset: media.preset.unwrap_or_else(|| media.codec.default_preset()),
            pixel_format: media.pixel_format,
        },
    })
}

// A form or confirmation can remain open while another tab changes this job.
// Compare under the queue lock so a stale action cannot overwrite that change.
fn check_revision(headers: &HeaderMap, revision: u64) -> Api<()> {
    if let Some(value) = headers.get("x-ferris-revision")
        && value != revision.to_string().as_str()
    {
        return Err(Problem::conflict(
            "This job changed in another tab. Reopen it to review the latest settings.",
        ));
    }
    Ok(())
}

async fn action(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(action): Json<Action>,
) -> Api<StatusCode> {
    let mut queue = app.queue.lock().unwrap();
    let job = queue
        .jobs
        .iter_mut()
        .find(|j| j.id == id)
        .ok_or_else(Problem::missing)?;
    check_revision(&headers, job.revision)?;
    if let Action::Configure { settings, .. } = &action {
        settings
            .validate(&app.config, Some(&job.video))
            .map_err(|err| Problem(StatusCode::UNPROCESSABLE_ENTITY, settings_message(&err)))?;
    }
    job.action(&app.job_dir(id), action)?;
    app.wake.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

async fn remove(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Api<StatusCode> {
    let dir = app.job_dir(id);
    let trash = files::stage(&app.root)?;
    {
        let mut queue = app.queue.lock().unwrap();
        let index = queue
            .jobs
            .iter()
            .position(|job| job.id == id)
            .ok_or_else(Problem::missing)?;
        check_revision(&headers, queue.jobs[index].revision)?;
        if queue.jobs[index].status.active() {
            return Err(Problem::conflict(
                "Pause or cancel the job before removing it.",
            ));
        }
        if !dir.symlink_metadata()?.is_dir() {
            return Err(Problem::conflict("The job directory changed."));
        }
        fs::rename(&dir, trash.path().join("removed"))?;
        queue.jobs.remove(index);
    }
    tokio::task::spawn_blocking(move || trash.close())
        .await
        .map_err(std::io::Error::other)??;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct QueueSettings {
    limit: usize,
}

async fn set_limit(State(app): State<App>, Json(settings): Json<QueueSettings>) -> Api<StatusCode> {
    if !(1..=8).contains(&settings.limit) {
        return Err(Problem::bad("Choose between 1 and 8 concurrent jobs."));
    }
    let mut queue = app.queue.lock().unwrap();
    save_json(&app.root.join("concurrency.json"), &settings.limit)?;
    queue.limit = settings.limit;
    app.wake.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

async fn quit(State(app): State<App>) -> Api<StatusCode> {
    let mut queue = app.queue.lock().unwrap();
    for job in &mut queue.jobs {
        if job.status == Status::Queued {
            job.action(&app.job_dir(job.id), Action::Pause)?;
        }
    }
    app.cancel.cancel();
    Ok(StatusCode::NO_CONTENT)
}
