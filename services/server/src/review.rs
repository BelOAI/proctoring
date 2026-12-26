//! Bounded recorded review. Signed URLs are only delivered after review
//! authorization. Storage receives no API headers.
use super::*;
use axum::{
    extract::Path,
    http::{HeaderValue, Method, header},
};
use std::collections::{BTreeMap, HashMap};

#[derive(Clone)]
pub struct BrowserAccess {
    issuer: Arc<OidcVerifier>,
    origins: Vec<String>,
}
impl BrowserAccess {
    pub fn new(issuer: Arc<OidcVerifier>) -> Self {
        let origins = env::var("REVIEW_BROWSER_ORIGINS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                let url = url::Url::parse(s).expect("invalid review origin");
                assert!(
                    url.scheme() == "https" && url.origin().ascii_serialization() == s,
                    "review origins must be canonical HTTPS origins"
                );
                s.to_owned()
            })
            .collect();
        Self { issuer, origins }
    }
}

fn browser_route(path: &str, method: &str) -> Option<Uuid> {
    let mut parts = path.strip_prefix("/v1/sessions/")?.splitn(2, '/');
    let id = parts.next()?.parse().ok()?;
    match (method, parts.next()?) {
        (
            "GET",
            "review/window"
            | "review/playlist.m3u8"
            | "annotations"
            | "coverage"
            | "analysis/events"
            | "analysis/recovery"
            | "analysis/findings"
            | "analysis/transcripts"
            | "playback",
        )
        | ("POST", "annotations") => Some(id),
        _ => None,
    }
}

async fn browser_grant(
    access: &BrowserAccess,
    headers: &HeaderMap,
    session: Uuid,
) -> Result<(), ApiError> {
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(unauthorized)?;
    let claims = access.issuer.validate(token).await?;
    let grants = access.issuer.proctoring_entitlements(&claims)?;
    let [grant] = grants.as_slice() else {
        return Err(forbidden());
    };
    let issued = claims
        .additional
        .get("iat")
        .and_then(|v| v.as_u64())
        .ok_or_else(forbidden)?;
    if grant.kind != "reviewer"
        || grant.session_id != Some(session)
        || !grant.scopes.iter().any(|s| s == "review:read")
        || grant
            .scopes
            .iter()
            .any(|s| !matches!(s.as_str(), "review:read" | "review:annotate"))
        || issued > chrono::Utc::now().timestamp() as u64
        || (claims.exp as u64).saturating_sub(issued) > 900
    {
        return Err(forbidden());
    }
    Ok(())
}

pub async fn cors(State(access): State<BrowserAccess>, request: Request, next: Next) -> Response {
    let Some(origin) = request.headers().get(header::ORIGIN).cloned() else {
        return next.run(request).await;
    };
    let preflight = request.method() == Method::OPTIONS;
    let method = if preflight {
        request
            .headers()
            .get(header::ACCESS_CONTROL_REQUEST_METHOD)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    } else {
        request.method().as_str()
    };
    let Some(session) = browser_route(request.uri().path(), method) else {
        return next.run(request).await;
    };
    if request.headers().get_all(header::ORIGIN).iter().count() != 1
        || !access
            .origins
            .iter()
            .any(|s| origin.as_bytes() == s.as_bytes())
    {
        return forbidden().into_response();
    }
    let mut response = if preflight {
        if request
            .headers()
            .get_all(header::ACCESS_CONTROL_REQUEST_HEADERS)
            .iter()
            .any(|v| {
                v.to_str().map_or(true, |s| {
                    s.split(',').any(|name| {
                        !matches!(
                            name.trim().to_ascii_lowercase().as_str(),
                            "authorization" | "content-type" | "cache-control" | "pragma"
                        )
                    })
                })
            })
        {
            return forbidden().into_response();
        }
        let mut response = StatusCode::NO_CONTENT.into_response();
        response.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST"),
        );
        response.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("Authorization, Content-Type, Cache-Control, Pragma"),
        );
        response
    } else {
        match browser_grant(&access, request.headers(), session).await {
            Ok(()) => next.run(request).await,
            Err(error) => error.into_response(),
        }
    };
    response
        .headers_mut()
        .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    response.headers_mut().append(
        header::VARY,
        HeaderValue::from_static(
            "Origin, Access-Control-Request-Method, Access-Control-Request-Headers",
        ),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    start_ms: i64,
    end_ms: i64,
    source_id: Option<String>,
}

#[derive(Serialize)]
pub struct Playlist {
    source_id: String,
    object_ids: Vec<Uuid>,
    start_ms: i64,
    end_ms: i64,
    manifest: String,
}

#[derive(Serialize)]
pub struct ReviewWindow {
    coverage: Vec<CoverageRange>,
    objects: Vec<PlaybackItem>,
    playlists: Vec<Playlist>,
    duration_ms: i64,
}

fn playlists(items: &[PlaybackItem], init: &HashMap<Uuid, i64>) -> Result<Vec<Playlist>, ApiError> {
    use std::fmt::Write;
    let mut tracks = BTreeMap::<&str, Vec<&PlaybackItem>>::new();
    for item in items {
        tracks.entry(&item.source_id).or_default().push(item);
    }
    let mut result = Vec::new();
    for (source, mut track) in tracks {
        track.sort_by_key(|item| item.started_at_ms);
        let mut current: Option<Playlist> = None;
        let mut last_end = 0;
        for item in track {
            if item.started_at_ms < last_end {
                return Err(conflict());
            }
            last_end = item.ended_at_ms;
            let Some(url) = item.url.as_deref() else {
                continue;
            };
            let Some(&bytes) = init.get(&item.object_id) else {
                continue;
            };
            if bytes <= 0 || bytes >= item.size_bytes || url.contains(['\r', '\n', '"']) {
                return Err(integrity_error());
            }
            if current.as_ref().is_some_and(|p| {
                p.end_ms != item.started_at_ms
                    || p.object_ids.len() >= 16
                    || item.ended_at_ms - p.start_ms > 300_000
            }) {
                result.push(current.take().unwrap());
            }
            let run=current.get_or_insert_with(||Playlist{
                source_id:source.to_owned(),start_ms:item.started_at_ms,end_ms:item.started_at_ms,object_ids:Vec::new(),
                manifest:"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-TARGETDURATION:30\n".into(),
            });
            if !run.object_ids.is_empty() {
                run.manifest.push_str("#EXT-X-DISCONTINUITY\n");
            }
            writeln!(run.manifest,"#EXT-X-MAP:URI=\"{url}\",BYTERANGE=\"{bytes}@0\"\n#EXTINF:{:.3},\n#EXT-X-BYTERANGE:{}@{bytes}\n{url}",
                (item.ended_at_ms-item.started_at_ms) as f64/1000.,item.size_bytes-bytes).map_err(|_|unavailable())?;
            run.end_ms = item.ended_at_ms;
            run.object_ids.push(item.object_id);
        }
        if let Some(run) = current {
            result.push(run);
        }
    }
    for run in &mut result {
        run.manifest.push_str("#EXT-X-ENDLIST\n");
    }
    Ok(result)
}

async fn read(
    state: &AppState,
    session: Uuid,
    headers: &HeaderMap,
    window: Window,
) -> Result<ReviewWindow, ApiError> {
    if window.start_ms < 0
        || window.end_ms <= window.start_ms
        || window.end_ms - window.start_ms > 300_000
        || window
            .source_id
            .as_ref()
            .is_some_and(|id| id.is_empty() || id.len() > 128)
    {
        return Err(invalid_request());
    }
    let (actor, _, duration_ms, expiry, retention) =
        authorized_review_session(state, session, headers, "review:annotation:read").await?;
    let page = media_page(
        state,
        session,
        PlaybackQuery {
            after_object_id: None,
            limit: Some(500),
        },
        &actor,
        expiry,
        retention,
        MediaScope::Window(window.start_ms, window.end_ms, window.source_id.clone()),
    )
    .await?
    .0;
    if page.next_object_id.is_some() {
        return Err(invalid_request());
    }
    let ids = page.items.iter().map(|i| i.object_id).collect::<Vec<_>>();
    let init=sqlx::query_as::<_,(Uuid,i64)>("SELECT object_id,initialization_bytes FROM evidence_objects WHERE session_id=$1 AND object_id=ANY($2) AND initialization_bytes IS NOT NULL")
        .bind(session).bind(ids).fetch_all(&state.db).await.map_err(|_|unavailable())?.into_iter().collect();
    let mut coverage = page
        .items
        .iter()
        .filter_map(|item| {
            Some(CoverageRange {
                source_id: item.source_id.clone(),
                started_at_ms: item.started_at_ms,
                ended_at_ms: item.ended_at_ms,
                state: review_coverage_state("verified", &item.media_validation_status)?,
            })
        })
        .collect::<Vec<_>>();
    let gaps=sqlx::query_as::<_,(String,serde_json::Value)>(
        "SELECT event_type,payload FROM session_events WHERE session_id=$1 AND review_start_ms<$3 AND review_end_ms>$2 AND ($4::text IS NULL OR payload->>'sourceId'=$4) LIMIT 501")
        .bind(session).bind(window.start_ms).bind(window.end_ms).bind(window.source_id)
        .fetch_all(&state.db).await.map_err(|_|unavailable())?;
    if gaps.len() > 500 {
        return Err(invalid_request());
    }
    coverage.extend(
        gaps.into_iter()
            .filter_map(|(kind, value)| coverage_range_from_event(&kind, &value).ok().flatten()),
    );
    Ok(ReviewWindow {
        coverage,
        playlists: playlists(&page.items, &init)?,
        objects: page.items,
        duration_ms,
    })
}

pub async fn window(
    State(state): State<AppState>,
    Path(session): Path<Uuid>,
    headers: HeaderMap,
    Query(query): Query<Window>,
) -> Result<impl IntoResponse, ApiError> {
    Ok((
        [(CACHE_CONTROL, "private, no-store")],
        Json(read(&state, session, &headers, query).await?),
    ))
}

pub async fn playlist(
    State(state): State<AppState>,
    Path(session): Path<Uuid>,
    headers: HeaderMap,
    Query(query): Query<Window>,
) -> Result<impl IntoResponse, ApiError> {
    if query.source_id.is_none() {
        return Err(invalid_request());
    }
    let from = query.start_ms;
    let run = read(&state, session, &headers, query)
        .await?
        .playlists
        .into_iter()
        .find(|p| p.start_ms <= from && p.end_ms > from)
        .ok_or_else(not_found)?;
    Ok((
        [
            (CACHE_CONTROL, "private, no-store"),
            (header::CONTENT_TYPE, "application/vnd.apple.mpegurl"),
        ],
        run.manifest,
    ))
}

pub fn valid_bounds(start: Option<i64>, end: Option<i64>) -> bool {
    match (start, end) {
        (None, None) => true,
        (Some(a), Some(b)) => a >= 0 && b > a && b - a <= 3_600_000,
        _ => false,
    }
}
