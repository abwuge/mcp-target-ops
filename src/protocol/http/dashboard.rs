use super::form;
use crate::{
    core::{
        activity::Query,
        config::Config,
        error::{Error, Result},
        state::AppState,
        util::constant_time_eq,
    },
    protocol::{html::escape, oauth_page},
};
use std::{
    collections::HashMap,
    io::Read,
    sync::{Arc, Mutex, OnceLock},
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

static FAILED_LOGINS: OnceLock<Mutex<HashMap<String, (Instant, usize)>>> = OnceLock::new();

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
        let ip = request
            .remote_addr()
            .map(|addr| addr.ip().to_string())
            .unwrap_or_else(|| "unknown".to_string());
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

fn failed_logins() -> &'static Mutex<HashMap<String, (Instant, usize)>> {
    FAILED_LOGINS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_rate_limited(ip: &str) -> bool {
    let mut attempts = failed_logins().lock().unwrap();
    is_rate_limited_at(&mut attempts, ip, Instant::now())
}

fn is_rate_limited_at(
    attempts: &mut HashMap<String, (Instant, usize)>,
    ip: &str,
    now: Instant,
) -> bool {
    attempts.retain(|_, (start, _)| now.saturating_duration_since(*start) < FAILURE_WINDOW);
    attempts
        .get(ip)
        .is_some_and(|(_, count)| *count >= MAX_FAILED_PER_WINDOW)
}

fn record_failed_attempt(ip: &str) -> bool {
    let mut attempts = failed_logins().lock().unwrap();
    record_failed_attempt_at(&mut attempts, ip, Instant::now())
}

fn record_failed_attempt_at(
    attempts: &mut HashMap<String, (Instant, usize)>,
    ip: &str,
    now: Instant,
) -> bool {
    attempts.retain(|_, (start, _)| now.saturating_duration_since(*start) < FAILURE_WINDOW);
    let entry = attempts.entry(ip.to_string()).or_insert((now, 0));
    entry.1 += 1;
    entry.1 >= MAX_FAILED_PER_WINDOW
}

fn clear_failed_attempts(ip: &str) {
    failed_logins().lock().unwrap().remove(ip);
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

fn login_page(request: Request, name: &str, error: Option<&str>, status: u16) -> Result<()> {
    let error_block = error
        .map(|error| {
            format!(
                "<div class=\"error\" role=\"alert\">{}</div>",
                escape(error)
            )
        })
        .unwrap_or_default();
    let html = LOGIN
        .replace("@@SERVER_NAME@@", &escape(name))
        .replace("@@AUTH_STYLES@@", oauth_page::shared_auth_styles())
        .replace("@@ERROR_BLOCK@@", &error_block)
        .replace(
            "@@ARIA_INVALID@@",
            if error.is_some() { "true" } else { "false" },
        );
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

    #[test]
    fn login_rate_limit_blocks_after_threshold_isolates_ips_and_expires() {
        let mut attempts = HashMap::new();
        let start = Instant::now();

        for i in 1..MAX_FAILED_PER_WINDOW {
            assert!(
                !record_failed_attempt_at(&mut attempts, "192.0.2.1", start),
                "attempt {i} should not be rate limited yet"
            );
            assert!(!is_rate_limited_at(&mut attempts, "192.0.2.1", start));
        }

        assert!(record_failed_attempt_at(&mut attempts, "192.0.2.1", start));
        assert!(is_rate_limited_at(&mut attempts, "192.0.2.1", start));
        // Different IP is completely unaffected.
        assert!(!is_rate_limited_at(&mut attempts, "192.0.2.2", start));

        // Window expiry clears the blocked IP automatically.
        let after_window = start + FAILURE_WINDOW;
        assert!(!is_rate_limited_at(
            &mut attempts,
            "192.0.2.1",
            after_window
        ));
        assert!(attempts.is_empty());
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
                "POST /dashboard/login HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
        assert!(!failed_logins().lock().unwrap().contains_key("127.0.0.1"));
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
}
