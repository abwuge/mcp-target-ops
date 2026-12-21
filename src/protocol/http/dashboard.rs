use super::{client_ip, form, header_value, public_base_url, request_from_trusted_proxy};
use crate::{
    core::{
        activity::Query,
        config::Config,
        error::{Error, Result},
        state::AppState,
        util::constant_time_eq,
    },
    protocol::{
        html::{escape, render_template},
        oauth_page,
    },
};
use std::{
    collections::{HashMap, VecDeque},
    io::Read,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};
use tiny_http::{Header, Method, Request, Response, StatusCode};

const HTML: &str = include_str!("../../../assets/dashboard.html");
const LOGIN: &str = include_str!("../../../assets/dashboard-login.html");
const CSS: &str = include_str!("../../../assets/dashboard.css");
const JS: &str = include_str!("../../../assets/dashboard.js");
const DIFF_JS: &str = include_str!("../../../assets/dashboard-diff.js");
const DETAIL_JS: &str = include_str!("../../../assets/dashboard-detail.js");
const COOKIE_NAME: &str = "target_ops_dashboard";
const COOKIE_LIFETIME_SECS: u64 = 12 * 60 * 60;
const MAX_LOGIN_BODY: u64 = 4096;
const MAX_FAILED_PER_WINDOW: usize = 12;
const FAILURE_WINDOW: Duration = Duration::from_secs(5 * 60);
const MAX_TRACKED_LOGIN_IPS: usize = 4096;

static FAILED_LOGINS: OnceLock<Mutex<HashMap<String, VecDeque<Instant>>>> = OnceLock::new();

pub(super) fn handle(
    state: Arc<AppState>,
    mut request: Request,
    method: Method,
    path: &str,
) -> Result<()> {
    let Some(password) = dashboard_password(&state.config) else {
        return respond(
            request,
            404,
            "application/json",
            br#"{"error":"not found"}"#.to_vec(),
            false,
        );
    };
    let Some(store) = state.activity.as_ref() else {
        return respond(
            request,
            404,
            "application/json",
            br#"{"error":"not found"}"#.to_vec(),
            false,
        );
    };

    if method == Method::Post && path == "/dashboard/login" {
        if !verify_same_origin(&state, &request) {
            return respond(
                request,
                403,
                "application/json",
                br#"{"error":"cross-origin request rejected"}"#.to_vec(),
                false,
            );
        }
        let mut body = Vec::new();
        request
            .as_reader()
            .take(MAX_LOGIN_BODY + 1)
            .read_to_end(&mut body)?;
        if body.len() as u64 > MAX_LOGIN_BODY {
            return respond(
                request,
                413,
                "text/plain",
                b"Request too large".to_vec(),
                false,
            );
        }
        let ip = client_ip(&state, &request);
        if is_rate_limited(&ip) {
            return login_page(
                request,
                &state.config.server.name,
                Some("尝试次数过多，请稍后重试。"),
                429,
            );
        }
        let params = form::parse_urlencoded(std::str::from_utf8(&body).unwrap_or_default());
        let submitted = params
            .ok()
            .and_then(|params| params.get("password").cloned());
        let right_password = submitted
            .as_deref()
            .is_some_and(|candidate| constant_time_eq(candidate.as_bytes(), password.as_bytes()));
        if !right_password {
            let limited = record_failed_attempt(&ip);
            return login_page(
                request,
                &state.config.server.name,
                Some(if limited {
                    "尝试次数过多，请稍后重试。"
                } else {
                    "密码不正确，请重试。"
                }),
                if limited { 429 } else { 401 },
            );
        }
        clear_failed_attempts(&ip);
        let token = store.issue_dashboard_session(password)?;
        return redirect(
            request,
            "/dashboard",
            Some(cookie_header(&token, &state.config)),
        );
    }

    let session_token = browser_cookie(&request);
    let logged_in = match session_token.as_deref() {
        Some(token) => store.dashboard_session_valid(token, password)?,
        None => false,
    };

    if method == Method::Get && matches!(path, "/dashboard" | "/dashboard/") && !logged_in {
        return login_page(request, &state.config.server.name, None, 200);
    }
    if !logged_in {
        return respond(
            request,
            401,
            "application/json",
            br#"{"error":"dashboard login required"}"#.to_vec(),
            false,
        );
    }
    if method == Method::Post && path == "/dashboard/logout" {
        if !verify_same_origin(&state, &request) {
            return respond(
                request,
                403,
                "application/json",
                br#"{"error":"cross-origin request rejected"}"#.to_vec(),
                false,
            );
        }
        if let Some(token) = session_token {
            store.revoke_dashboard_session(&token)?;
        }
        return redirect(
            request,
            "/dashboard",
            Some(cookie_header("", &state.config)),
        );
    }
    if method != Method::Get {
        return respond(
            request,
            405,
            "application/json",
            br#"{"error":"method not allowed"}"#.to_vec(),
            false,
        );
    }

    match path {
        "/dashboard" | "/dashboard/" => respond(
            request,
            200,
            "text/html; charset=utf-8",
            HTML.as_bytes().to_vec(),
            false,
        ),
        "/dashboard/app.css" => respond(
            request,
            200,
            "text/css; charset=utf-8",
            CSS.as_bytes().to_vec(),
            false,
        ),
        "/dashboard/app.js" => respond(
            request,
            200,
            "text/javascript; charset=utf-8",
            JS.as_bytes().to_vec(),
            false,
        ),
        "/dashboard/diff.js" => respond(
            request,
            200,
            "text/javascript; charset=utf-8",
            DIFF_JS.as_bytes().to_vec(),
            false,
        ),
        "/dashboard/detail.js" => respond(
            request,
            200,
            "text/javascript; charset=utf-8",
            DETAIL_JS.as_bytes().to_vec(),
            false,
        ),
        "/dashboard/api/call" => {
            let params = match form::parse_query(request.url()) {
                Ok(params) => params,
                Err(_) => {
                    return respond(
                        request,
                        400,
                        "application/json",
                        br#"{"error":"invalid query string"}"#.to_vec(),
                        false,
                    )
                }
            };
            let id = params
                .get("id")
                .and_then(|s| s.parse::<i64>().ok())
                .filter(|id| *id > 0);
            let Some(id) = id else {
                return respond(
                    request,
                    400,
                    "application/json",
                    br#"{"error":"invalid call id"}"#.to_vec(),
                    false,
                );
            };
            match store.call_details(id) {
                Ok(Some(detail)) => respond(
                    request,
                    200,
                    "application/json",
                    serde_json::to_vec(&detail)?,
                    false,
                ),
                Ok(None) => respond(
                    request,
                    404,
                    "application/json",
                    br#"{"error":"call not found"}"#.to_vec(),
                    false,
                ),
                Err(err) => {
                    eprintln!("mcp-target-ops detail query failed: {err}");
                    respond(
                        request,
                        500,
                        "application/json",
                        br#"{"error":"detail query failed"}"#.to_vec(),
                        false,
                    )
                }
            }
        }
        "/dashboard/api" => {
            let params = match form::parse_query(request.url()) {
                Ok(params) => params,
                Err(_) => {
                    return respond(
                        request,
                        400,
                        "application/json",
                        br#"{"error":"invalid query string"}"#.to_vec(),
                        false,
                    )
                }
            };
            let query = Query {
                hours: params.get("hours").and_then(|s| s.parse().ok()),
                limit: params.get("limit").and_then(|s| s.parse().ok()),
                before: params.get("before").and_then(|s| s.parse().ok()),
                session: params.get("session").cloned(),
                client: params.get("client").cloned(),
                target: params.get("target").cloned(),
                tool: params.get("tool").cloned(),
                status: params.get("status").cloned(),
                search: params.get("search").cloned(),
            };
            match store.query(query) {
                Ok(data) => respond(
                    request,
                    200,
                    "application/json",
                    serde_json::to_vec(&data)?,
                    false,
                ),
                Err(err) => {
                    eprintln!("mcp-target-ops dashboard query failed: {err}");
                    respond(
                        request,
                        500,
                        "application/json",
                        br#"{"error":"dashboard query failed"}"#.to_vec(),
                        false,
                    )
                }
            }
        }
        _ => respond(
            request,
            404,
            "application/json",
            br#"{"error":"not found"}"#.to_vec(),
            false,
        ),
    }
}

fn dashboard_password(config: &Config) -> Option<&str> {
    config.activity.dashboard_password.as_deref().or_else(|| {
        config
            .server
            .oauth_enabled
            .then_some(config.server.oauth_authorization_password.as_deref())
            .flatten()
    })
}

fn failed_logins() -> &'static Mutex<HashMap<String, VecDeque<Instant>>> {
    FAILED_LOGINS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_failed_logins() -> MutexGuard<'static, HashMap<String, VecDeque<Instant>>> {
    failed_logins()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn prune_login_attempts(attempts: &mut HashMap<String, VecDeque<Instant>>, now: Instant) {
    attempts.retain(|_, timestamps| {
        while let Some(&oldest) = timestamps.front() {
            if now.saturating_duration_since(oldest) >= FAILURE_WINDOW {
                timestamps.pop_front();
            } else {
                break;
            }
        }
        !timestamps.is_empty()
    });
}

fn is_rate_limited(ip: &str) -> bool {
    let mut attempts = lock_failed_logins();
    is_rate_limited_at(&mut attempts, ip, Instant::now())
}

fn is_rate_limited_at(
    attempts: &mut HashMap<String, VecDeque<Instant>>,
    ip: &str,
    now: Instant,
) -> bool {
    prune_login_attempts(attempts, now);
    attempts
        .get(ip)
        .is_some_and(|timestamps| timestamps.len() >= MAX_FAILED_PER_WINDOW)
}

fn record_failed_attempt(ip: &str) -> bool {
    let mut attempts = lock_failed_logins();
    record_failed_attempt_at(&mut attempts, ip, Instant::now(), MAX_TRACKED_LOGIN_IPS)
}

fn record_failed_attempt_at(
    attempts: &mut HashMap<String, VecDeque<Instant>>,
    ip: &str,
    now: Instant,
    max_tracked_ips: usize,
) -> bool {
    prune_login_attempts(attempts, now);
    if !attempts.contains_key(ip) && attempts.len() >= max_tracked_ips {
        if let Some(evict_ip) = attempts
            .iter()
            .min_by_key(|(_, timestamps)| timestamps.back().copied())
            .map(|(tracked_ip, _)| tracked_ip.clone())
        {
            attempts.remove(&evict_ip);
        }
    }
    let entry = attempts.entry(ip.to_string()).or_default();
    entry.push_back(now);
    entry.len() >= MAX_FAILED_PER_WINDOW
}

fn clear_failed_attempts(ip: &str) {
    lock_failed_logins().remove(ip);
}

fn parse_origin_tuple(raw: &str) -> Option<(String, String, u16)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !matches!(parsed.path(), "" | "/")
    {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let port = parsed.port_or_known_default()?;
    Some((parsed.scheme().to_string(), host, port))
}

fn verify_same_origin(state: &AppState, request: &Request) -> bool {
    let sec_fetch_site = header_value(request, "sec-fetch-site");
    let origin = header_value(request, "origin");

    if sec_fetch_site.is_none() && origin.is_none() {
        return false;
    }

    if let Some(site) = sec_fetch_site {
        if !site.trim().eq_ignore_ascii_case("same-origin") {
            return false;
        }
    }

    if let Some(origin_header) = origin {
        let Some(actual) = parse_origin_tuple(origin_header) else {
            return false;
        };
        let base_url = public_base_url(state, request);
        let Some(expected) = parse_origin_tuple(&base_url) else {
            return false;
        };
        if actual == expected {
            return true;
        }
        // When serving plain HTTP directly without public_base_url or a trusted proxy
        // specifying X-Forwarded-Proto, public_base_url() defaults non-loopback hosts to
        // https; allow matching http://<same host:port> on direct plain-HTTP connections.
        let allow_direct_http_scheme = state.config.server.public_base_url.is_none()
            && !(request_from_trusted_proxy(state, request)
                && header_value(request, "x-forwarded-proto").is_some());
        if allow_direct_http_scheme
            && actual.0 == "http"
            && actual.1 == expected.1
            && (actual.2 == expected.2
                || (expected.0 == "https" && expected.2 == 443 && actual.2 == 80))
        {
            return true;
        }
        return false;
    }

    true
}

fn browser_cookie(request: &Request) -> Option<String> {
    for header in request.headers() {
        if !header.field.equiv("Cookie") {
            continue;
        }
        for part in header.value.as_str().split(';') {
            let Some((name, token)) = part.trim().split_once('=') else {
                continue;
            };
            if name == COOKIE_NAME
                && token.len() == 43
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Some(token.to_owned());
            }
        }
    }
    None
}

fn cookie_header(token: &str, config: &Config) -> String {
    let secure = if config
        .server
        .public_base_url
        .as_ref()
        .is_some_and(|url| url.starts_with("https://"))
    {
        "; Secure"
    } else {
        ""
    };
    let lifetime = if token.is_empty() {
        0
    } else {
        COOKIE_LIFETIME_SECS
    };
    format!("{COOKIE_NAME}={token}; Path=/dashboard; HttpOnly; SameSite=Strict; Max-Age={lifetime}{secure}")
}

fn render_login_html(name: &str, error: Option<&str>) -> String {
    let error_block = error
        .map(|error| {
            format!(
                "<div class=\"error\" role=\"alert\">{}</div>",
                escape(error)
            )
        })
        .unwrap_or_default();
    let escaped_name = escape(name);
    let aria_invalid = if error.is_some() { "true" } else { "false" };
    render_template(
        LOGIN,
        &[
            ("@@SERVER_NAME@@", &escaped_name),
            ("@@AUTH_STYLES@@", oauth_page::shared_auth_styles()),
            ("@@ERROR_BLOCK@@", &error_block),
            ("@@ARIA_INVALID@@", aria_invalid),
        ],
    )
}

fn login_page(request: Request, name: &str, error: Option<&str>, status: u16) -> Result<()> {
    let html = render_login_html(name, error);
    respond(
        request,
        status,
        "text/html; charset=utf-8",
        html.into_bytes(),
        true,
    )
}

fn redirect(request: Request, path: &str, cookie: Option<String>) -> Result<()> {
    let mut response = Response::empty(StatusCode(303));
    add_headers(&mut response, false);
    response.add_header(header("Location", path));
    if let Some(cookie) = cookie {
        response.add_header(header("Set-Cookie", &cookie));
    }
    request.respond(response).map_err(Error::Io)
}

fn respond(request: Request, status: u16, mime: &str, data: Vec<u8>, login: bool) -> Result<()> {
    let mut response = Response::from_data(data).with_status_code(StatusCode(status));
    response.add_header(header("Content-Type", mime));
    add_headers(&mut response, login);
    request.respond(response).map_err(Error::Io)
}

fn add_headers<R: Read>(response: &mut Response<R>, login: bool) {
    response.add_header(header("Cache-Control", "private, no-store"));
    response.add_header(header("Pragma", "no-cache"));
    response.add_header(header("X-Content-Type-Options", "nosniff"));
    response.add_header(header("Referrer-Policy", "no-referrer"));
    response.add_header(header("X-Frame-Options", "DENY"));
    response.add_header(header("Content-Security-Policy", if login {
        "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    } else {
        "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    }));
}
fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid dashboard header")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dashboard_reuses_existing_oauth_consent_password_by_default() {
        let mut config = Config::default();
        config.activity.dashboard_password = None;
        config.server.oauth_enabled = true;
        config.server.oauth_authorization_password = Some("same-password".into());
        assert_eq!(dashboard_password(&config), Some("same-password"));
        config.activity.dashboard_password = Some("admin-override".into());
        assert_eq!(dashboard_password(&config), Some("admin-override"));
        config.activity.dashboard_password = None;
        config.server.oauth_enabled = false;
        assert_eq!(dashboard_password(&config), None);
        config.server.oauth_enabled = true;
        config.server.oauth_authorization_password = None;
        assert_eq!(dashboard_password(&config), None);
    }

    #[test]
    fn login_page_reuses_oauth_styles_without_usernames() {
        assert!(LOGIN.contains("name=\"password\""));
        assert!(!LOGIN.contains("name=\"username\""));
        assert!(oauth_page::shared_auth_styles().contains(".password-field"));
        assert!(HTML.contains("id=\"callsTable\""));
        assert!(CSS.contains(".sidebar"));
        assert!(JS.contains("fetch("));
        assert!(HTML.contains("/dashboard/diff.js"));
        assert!(HTML.contains("/dashboard/detail.js"));
        assert!(DIFF_JS.contains("diff-line"));
        assert!(DETAIL_JS.contains("raw-details"));
        assert!(DETAIL_JS.contains("DashboardDiff.renderDiff"));
        for boilerplate in [
            "mcp:activity:read",
            "识别置信度",
            "MCP Session",
            "大型内容有长度上限",
            "/ SQLite",
            "JSON-RPC 错误码",
        ] {
            assert!(
                !HTML.contains(boilerplate),
                "unexpected UI boilerplate: {boilerplate}"
            );
        }
        assert!(!LOGIN.contains("无需用户名"));
        assert!(!LOGIN.contains("只读访问"));
    }

    #[test]
    fn cookies_are_host_only_and_https_aware() {
        let mut config = Config::default();
        config.server.public_base_url = Some("https://service.example.com".into());
        let cookie = cookie_header("abc", &config);
        assert!(cookie.contains("HttpOnly; SameSite=Strict"));
        assert!(cookie.contains("; Secure"));
        assert!(cookie.contains("Path=/dashboard"));
        assert!(!cookie.contains("Domain="));
        assert!(cookie_header("", &config).contains("Max-Age=0"));
    }

    fn dashboard_http_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn login_page_resists_second_order_template_injection() {
        let html = render_login_html("Srv @@AUTH_STYLES@@ @@ERROR_BLOCK@@", Some("错误"));
        assert!(!html.contains("@@AUTH_STYLES@@"));
        assert!(!html.contains("@@ERROR_BLOCK@@"));
        assert!(!html.contains("@@ARIA_INVALID@@"));
        assert_eq!(html.matches(r#"role="alert""#).count(), 1);
    }

    #[test]
    fn login_rate_limit_sliding_window_bounds_table_and_expires() {
        let mut attempts: HashMap<String, VecDeque<Instant>> = HashMap::new();
        let start = Instant::now();

        for i in 1..MAX_FAILED_PER_WINDOW {
            assert!(
                !record_failed_attempt_at(
                    &mut attempts,
                    "192.0.2.1",
                    start + Duration::from_secs(i as u64),
                    100
                ),
                "attempt {i} should not be rate limited yet"
            );
            assert!(!is_rate_limited_at(
                &mut attempts,
                "192.0.2.1",
                start + Duration::from_secs(i as u64)
            ));
        }

        assert!(record_failed_attempt_at(
            &mut attempts,
            "192.0.2.1",
            start + Duration::from_secs(20),
            100
        ));
        assert!(is_rate_limited_at(
            &mut attempts,
            "192.0.2.1",
            start + Duration::from_secs(20)
        ));
        // Different IP is completely unaffected.
        assert!(!is_rate_limited_at(
            &mut attempts,
            "192.0.2.2",
            start + Duration::from_secs(20)
        ));

        // Sliding window: once the earliest failure expires, IP drops below threshold.
        assert!(!is_rate_limited_at(
            &mut attempts,
            "192.0.2.1",
            start + Duration::from_secs(1) + FAILURE_WINDOW
        ));
        // Once all attempts expire, the map is cleaned up.
        assert!(!is_rate_limited_at(
            &mut attempts,
            "192.0.2.1",
            start + Duration::from_secs(20) + FAILURE_WINDOW
        ));
        assert!(attempts.is_empty());

        // Bounded tracking table evicts oldest entry when capacity is reached.
        let mut bounded: HashMap<String, VecDeque<Instant>> = HashMap::new();
        record_failed_attempt_at(&mut bounded, "198.51.100.1", start, 2);
        record_failed_attempt_at(
            &mut bounded,
            "198.51.100.2",
            start + Duration::from_secs(1),
            2,
        );
        record_failed_attempt_at(
            &mut bounded,
            "198.51.100.3",
            start + Duration::from_secs(2),
            2,
        );
        assert_eq!(bounded.len(), 2);
        assert!(!bounded.contains_key("198.51.100.1"));
        assert!(bounded.contains_key("198.51.100.2"));
        assert!(bounded.contains_key("198.51.100.3"));
    }

    #[test]
    fn dashboard_login_rate_limit_blocks_correct_password_and_clears_on_success() {
        use std::{
            io::{Read, Write},
            net::TcpStream,
            thread,
        };
        use tempfile::tempdir;
        use tiny_http::Server;

        let _test_lock = dashboard_http_test_lock();

        struct FailedLoginGuard(&'static [&'static str]);
        impl Drop for FailedLoginGuard {
            fn drop(&mut self) {
                for ip in self.0 {
                    clear_failed_attempts(ip);
                }
            }
        }

        let _guard = FailedLoginGuard(&["127.0.0.1", "198.51.100.10"]);
        clear_failed_attempts("127.0.0.1");
        clear_failed_attempts("198.51.100.10");

        let temp = tempdir().expect("temporary directory");
        let mut config = Config::default();
        config.server.runtime_dir = temp.path().join("runtime");
        config.server.oauth_state_file = None;
        config.activity.enabled = true;
        config.activity.database_path = temp.path().join("activity/calls.sqlite3");
        config.activity.dashboard_password = Some("correct-dashboard-pass".into());
        let state = Arc::new(AppState::new(config).expect("state initializes"));

        let server = Server::http("127.0.0.1:0").expect("bind ephemeral port");
        let addr = server.server_addr().to_ip().expect("tcp address");
        // Total requests:
        // 1 wrong + 1 right (proves success clears count & ignores other blocked IP)
        // + MAX_FAILED_PER_WINDOW wrong + 1 right (proves 429 blocks even right password)
        let total_requests = 2 + MAX_FAILED_PER_WINDOW + 1;

        let server_state = Arc::clone(&state);
        let worker = thread::spawn(move || {
            for _ in 0..total_requests {
                let request = server.recv().expect("incoming request");
                handle(
                    Arc::clone(&server_state),
                    request,
                    Method::Post,
                    "/dashboard/login",
                )
                .expect("dashboard handler responds");
            }
        });

        let post_login = |password: &str| -> String {
            let body = format!("password={password}");
            let mut stream = TcpStream::connect(addr).expect("connect to dashboard test server");
            let req = format!(
                "POST /dashboard/login HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nSec-Fetch-Site: same-origin\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(req.as_bytes()).expect("write request");
            stream.flush().expect("flush request");
            let mut response = String::new();
            stream.read_to_string(&mut response).expect("read response");
            response
        };

        // Block an unrelated IP first and ensure 127.0.0.1 is unaffected.
        for _ in 0..MAX_FAILED_PER_WINDOW {
            record_failed_attempt("198.51.100.10");
        }
        assert!(is_rate_limited("198.51.100.10"));

        let first_wrong = post_login("wrong-pass");
        assert!(
            first_wrong.starts_with("HTTP/1.1 401"),
            "expected 401, got: {first_wrong}"
        );
        assert!(!first_wrong.to_ascii_lowercase().contains("set-cookie:"));

        let valid_login = post_login("correct-dashboard-pass");
        assert!(
            valid_login.starts_with("HTTP/1.1 303"),
            "expected 303, got: {valid_login}"
        );
        assert!(
            valid_login
                .to_ascii_lowercase()
                .contains("set-cookie: target_ops_dashboard="),
            "expected session cookie, got: {valid_login}"
        );
        // Successful login cleared 127.0.0.1 failures while leaving the other IP limited.
        assert!(!lock_failed_logins().contains_key("127.0.0.1"));
        assert!(is_rate_limited("198.51.100.10"));

        // Exhaust the failure threshold for 127.0.0.1.
        for attempt in 1..=MAX_FAILED_PER_WINDOW {
            let resp = post_login("wrong-pass");
            let expected_status = if attempt < MAX_FAILED_PER_WINDOW {
                "HTTP/1.1 401"
            } else {
                "HTTP/1.1 429"
            };
            assert!(
                resp.starts_with(expected_status),
                "attempt {attempt}: expected {expected_status}, got: {resp}"
            );
            assert!(
                !resp.to_ascii_lowercase().contains("set-cookie:"),
                "attempt {attempt}: unexpected Set-Cookie in {resp}"
            );
        }

        // Once rate-limited, even the correct password must be rejected with 429 and no Set-Cookie.
        let blocked_valid = post_login("correct-dashboard-pass");
        assert!(
            blocked_valid.starts_with("HTTP/1.1 429"),
            "expected 429 for rate-limited correct password, got: {blocked_valid}"
        );
        assert!(
            blocked_valid.contains("尝试次数过多"),
            "expected rate limit message in body, got: {blocked_valid}"
        );
        assert!(
            !blocked_valid.to_ascii_lowercase().contains("set-cookie:"),
            "must not issue Set-Cookie when rate-limited: {blocked_valid}"
        );

        worker.join().expect("server thread completes cleanly");
    }

    #[test]
    fn dashboard_login_and_logout_enforce_same_origin_and_trusted_proxy_ip_isolation() {
        use std::{
            io::{Read, Write},
            net::TcpStream,
            thread,
        };
        use tempfile::tempdir;
        use tiny_http::Server;

        let _test_lock = dashboard_http_test_lock();
        clear_failed_attempts("203.0.113.10");
        clear_failed_attempts("203.0.113.11");

        let temp = tempdir().expect("temporary directory");
        let mut config = Config::default();
        config.server.runtime_dir = temp.path().join("runtime");
        config.server.oauth_state_file = None;
        config.server.trusted_proxies = vec!["127.0.0.1".to_string()];
        config.activity.enabled = true;
        config.activity.database_path = temp.path().join("activity/calls.sqlite3");
        config.activity.dashboard_password = Some("dash-pass".into());
        let state = Arc::new(AppState::new(config).expect("state initializes"));

        let server = Server::http("127.0.0.1:0").expect("bind ephemeral port");
        let addr = server.server_addr().to_ip().expect("tcp address");
        let paths = [
            "/dashboard/login",  // 1: missing Origin & Sec-Fetch-Site -> 403
            "/dashboard/login",  // 2: cross-origin Origin -> 403
            "/dashboard/login",  // 3: Sec-Fetch-Site: cross-site -> 403
            "/dashboard/login",  // 4: client A valid login via trusted proxy -> 303
            "/dashboard/logout", // 5: cross-site logout -> 403 (session kept!)
            "/dashboard/logout", // 6: same-origin logout -> 303 (session revoked!)
            "/dashboard/login",  // 7: client B still allowed even if client A is rate-limited
        ];
        let server_state = Arc::clone(&state);
        let worker = thread::spawn(move || {
            for path in paths {
                let request = server.recv().expect("incoming request");
                handle(Arc::clone(&server_state), request, Method::Post, path)
                    .expect("dashboard handler responds");
            }
        });

        let send = |raw: String| -> String {
            let mut stream = TcpStream::connect(addr).expect("connect");
            stream.write_all(raw.as_bytes()).expect("write");
            stream.flush().expect("flush");
            let mut resp = String::new();
            stream.read_to_string(&mut resp).expect("read");
            resp
        };

        let body = "password=dash-pass";
        // 1. Missing both headers -> 403
        let r1 = send(format!(
            "POST /dashboard/login HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));
        assert!(r1.starts_with("HTTP/1.1 403"), "got: {r1}");

        // 2. Cross-origin Origin -> 403
        let r2 = send(format!(
            "POST /dashboard/login HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));
        assert!(r2.starts_with("HTTP/1.1 403"), "got: {r2}");

        // 3. Cross-site Sec-Fetch-Site -> 403
        let r3 = send(format!(
            "POST /dashboard/login HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nSec-Fetch-Site: cross-site\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));
        assert!(r3.starts_with("HTTP/1.1 403"), "got: {r3}");

        // 4. Valid same-origin login from client A (203.0.113.10) behind trusted proxy 127.0.0.1
        let r4 = send(format!(
            "POST /dashboard/login HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nSec-Fetch-Site: same-origin\r\nX-Forwarded-For: 198.51.100.99, 203.0.113.10\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));
        assert!(r4.starts_with("HTTP/1.1 303"), "got: {r4}");
        let cookie_token = r4
            .lines()
            .find_map(|line| {
                let lower = line.to_ascii_lowercase();
                if lower.starts_with("set-cookie:") {
                    line.split("target_ops_dashboard=")
                        .nth(1)
                        .and_then(|rest| rest.split(';').next())
                        .map(str::to_string)
                } else {
                    None
                }
            })
            .expect("session cookie returned");

        // 5. Cross-origin logout must return 403 and NOT revoke session.
        let r5 = send(format!(
            "POST /dashboard/logout HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nCookie: {COOKIE_NAME}={cookie_token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ));
        assert!(r5.starts_with("HTTP/1.1 403"), "got: {r5}");
        assert!(state
            .activity
            .as_ref()
            .unwrap()
            .dashboard_session_valid(&cookie_token, "dash-pass")
            .unwrap());

        // 6. Same-origin logout revokes session.
        let r6 = send(format!(
            "POST /dashboard/logout HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nSec-Fetch-Site: same-origin\r\nCookie: {COOKIE_NAME}={cookie_token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ));
        assert!(r6.starts_with("HTTP/1.1 303"), "got: {r6}");
        assert!(!state
            .activity
            .as_ref()
            .unwrap()
            .dashboard_session_valid(&cookie_token, "dash-pass")
            .unwrap());

        // 7. Rate-limit client A (203.0.113.10); client B (203.0.113.11) behind same trusted proxy must still log in.
        for _ in 0..MAX_FAILED_PER_WINDOW {
            record_failed_attempt("203.0.113.10");
        }
        assert!(is_rate_limited("203.0.113.10"));
        let r7 = send(format!(
            "POST /dashboard/login HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nSec-Fetch-Site: same-origin\r\nX-Forwarded-For: 203.0.113.11\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));
        assert!(
            r7.starts_with("HTTP/1.1 303"),
            "client B should not be locked by client A: {r7}"
        );

        clear_failed_attempts("203.0.113.10");
        clear_failed_attempts("203.0.113.11");
        worker.join().expect("server thread completes");
    }

    #[test]
    fn dashboard_assets_keep_safe_dom_rendering_and_interactive_controls() {
        for expected in [
            "id=\"targetFilter\"",
            "id=\"errorMetricCard\"",
            "id=\"exportCsv\"",
            "id=\"exportJson\"",
            "id=\"prevCall\"",
            "id=\"nextCall\"",
            "id=\"drawerPos\"",
            "id=\"drawerQuickActions\"",
        ] {
            assert!(
                HTML.contains(expected),
                "dashboard HTML missing expected control: {expected}"
            );
        }
        for (name, source) in [
            ("dashboard.js", JS),
            ("dashboard-detail.js", DETAIL_JS),
            ("dashboard-diff.js", DIFF_JS),
        ] {
            for unsafe_sink in ["innerHTML", "outerHTML", "insertAdjacentHTML"] {
                assert!(
                    !source.contains(unsafe_sink),
                    "{name} must not use unsafe DOM sink {unsafe_sink}"
                );
            }
        }
    }

    #[test]
    fn dashboard_api_supports_target_filter_top_targets_and_call_details() {
        use crate::core::{
            activity::{now_ms, Caller, Event},
            audit::CallDetails,
        };
        use std::{
            io::{Read, Write},
            net::TcpStream,
            thread,
        };
        use tempfile::tempdir;
        use tiny_http::Server;

        let _test_lock = dashboard_http_test_lock();

        let temp = tempdir().expect("temporary directory");
        let mut config = Config::default();
        config.server.runtime_dir = temp.path().join("runtime");
        config.server.oauth_state_file = None;
        config.activity.enabled = true;
        config.activity.database_path = temp.path().join("activity/calls.sqlite3");
        config.activity.dashboard_password = Some("api-test-pass".into());
        let state = Arc::new(AppState::new(config).expect("state initializes"));

        let store = state.activity.as_ref().expect("activity store enabled");
        let token = store
            .issue_dashboard_session("api-test-pass")
            .expect("session issued");

        let mut caller = Caller::from_scoped_session("sess-http", "oauth-grant:g1");
        caller.client_name = Some("Claude Code".into());
        let now = now_ms();
        for (idx, (name, status, target, cmd)) in [
            ("exec", "ok", Some("ssh:web-1"), Some("ls -la")),
            ("exec", "error", Some("ssh:web-1"), Some("nginx -t")),
            ("file_read", "ok", Some("ssh:db-1"), None),
            ("server_info", "ok", None, None),
            ("ping", "ok", Some(""), None),
        ]
        .into_iter()
        .enumerate()
        {
            store
                .record(Event {
                    caller: caller.clone(),
                    started_ms: now - (5_000 - idx as i64 * 100),
                    duration_ms: 12.0 + idx as f64,
                    kind: "tool",
                    name: name.into(),
                    status,
                    target: target.map(str::to_string),
                    argument_keys: vec![],
                    rpc_error_code: if status == "error" {
                        Some(-32001)
                    } else {
                        None
                    },
                    details: cmd.map(|c| {
                        CallDetails::from_arguments(name, Some(&serde_json::json!({"command": c})))
                    }),
                })
                .expect("record activity event");
        }

        let server = Server::http("127.0.0.1:0").expect("bind ephemeral port");
        let addr = server.server_addr().to_ip().expect("tcp address");
        let server_state = Arc::clone(&state);
        let worker = thread::spawn(move || {
            for _ in 0..6 {
                let request = server.recv().expect("incoming request");
                let path = request
                    .url()
                    .split('?')
                    .next()
                    .unwrap_or(request.url())
                    .to_string();
                handle(Arc::clone(&server_state), request, Method::Get, &path)
                    .expect("dashboard handler responds");
            }
        });

        let get_json = |uri: &str| -> (String, serde_json::Value) {
            let mut stream = TcpStream::connect(addr).expect("connect");
            let req = format!(
                "GET {uri} HTTP/1.1\r\nHost: {addr}\r\nCookie: {COOKIE_NAME}={token}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).expect("write");
            stream.flush().expect("flush");
            let mut raw = String::new();
            stream.read_to_string(&mut raw).expect("read");
            let (head, body) = raw.split_once("\r\n\r\n").expect("http response framing");
            let status_line = head.lines().next().unwrap_or_default().to_string();
            let parsed = serde_json::from_str(body).expect("valid json body");
            (status_line, parsed)
        };

        // 1. Unfiltered API includes top_targets sorted by count DESC without empty targets.
        let (s1, d1) = get_json("/dashboard/api?hours=24");
        assert!(s1.starts_with("HTTP/1.1 200"), "got: {s1}");
        assert_eq!(d1["summary"]["count"], 5);
        assert_eq!(
            d1["top_targets"],
            serde_json::json!([
                {"name": "ssh:web-1", "count": 2, "errors": 1},
                {"name": "ssh:db-1", "count": 1, "errors": 0},
            ])
        );

        // 2. Target query parameter filters calls and summary.
        let (s2, d2) = get_json("/dashboard/api?hours=24&target=ssh%3Aweb-1");
        assert!(s2.starts_with("HTTP/1.1 200"), "got: {s2}");
        assert_eq!(d2["summary"]["count"], 2);
        assert_eq!(d2["summary"]["errors"], 1);
        assert_eq!(d2["calls"].as_array().unwrap().len(), 2);
        assert!(d2["calls"]
            .as_array()
            .unwrap()
            .iter()
            .all(|call| call["target"] == "ssh:web-1"));

        // 3. Multi-condition combination: target + status + tool.
        let (s3, d3) =
            get_json("/dashboard/api?hours=24&target=ssh%3Aweb-1&status=error&tool=exec");
        assert!(s3.starts_with("HTTP/1.1 200"), "got: {s3}");
        assert_eq!(d3["summary"]["count"], 1);
        assert_eq!(d3["calls"][0]["name"], "exec");
        assert_eq!(d3["calls"][0]["status"], "error");
        let target_call_id = d3["calls"][0]["id"].as_i64().unwrap();

        // 4. Call detail API returns full metadata for deep linking.
        let (s4, d4) = get_json(&format!("/dashboard/api/call?id={target_call_id}"));
        assert!(s4.starts_with("HTTP/1.1 200"), "got: {s4}");
        assert_eq!(d4["id"], target_call_id);
        assert_eq!(d4["name"], "exec");
        assert_eq!(d4["target"], "ssh:web-1");
        assert_eq!(d4["status"], "error");
        assert_eq!(d4["client"], "Claude Code");
        assert_eq!(d4["command"], "nginx -t");

        // 5. Missing call ID returns 404.
        let (s5, _) = get_json("/dashboard/api/call?id=999999");
        assert!(s5.starts_with("HTTP/1.1 404"), "got: {s5}");

        // 6. Non-numeric call ID returns 400.
        let (s6, _) = get_json("/dashboard/api/call?id=not-a-number");
        assert!(s6.starts_with("HTTP/1.1 400"), "got: {s6}");

        worker.join().expect("server thread completes");
    }
}
