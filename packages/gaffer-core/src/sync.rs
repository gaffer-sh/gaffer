//! Cloud sync — uploads pending test runs to the Gaffer dashboard.
//!
//! ## Design
//! After `end_run()` inserts a pending_upload row, the JS shim calls `sync()`.
//! This module reads all pending uploads from SQLite and POSTs them to the
//! `/api/v1/ingest` endpoint. On success, the pending_upload is deleted and
//! `synced_at` is set on the test run. On failure, the attempt count is
//! incremented (max 5 retries). A 429 is not a failure: the sync stops and
//! leaves the rest of the queue for the next sync.
//!
//! Each POST carries the local run id as an `Idempotency-Key` header, so a
//! server that honours it can drop a repeat of a run it already accepted.
//!
//! Uses `ureq` (blocking HTTP) instead of `reqwest` (async) because `sync()`
//! runs after test output — no need for tokio/async complexity.

use serde::{Deserialize, Serialize};

use crate::db::Database;
use crate::types::{
    CiContext, CoverageMetrics, FailingSince, FileCoverageEntry, SyncResult, SyncedReport, TestEvent, Verdict,
};
use crate::upload::dashboard_session_url;

/// Failed sends before an upload is left for `gaffer doctor` to report.
pub const MAX_ATTEMPTS: i32 = 5;
const DEFAULT_API_URL: &str = "https://app.gaffer.sh";

/// JSON payload matching the dashboard's IngestPayload type.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestPayload {
    pub run_id: String,
    pub framework: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci_provider: Option<String>,
    #[serde(flatten)]
    pub ci: CiContext,
    pub started_at: String,
    pub finished_at: String,
    pub summary: IngestSummary,
    pub tests: Vec<IngestTest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<IngestCoverage>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestCoverage {
    pub format: String,
    pub lines: CoverageMetrics,
    pub branches: CoverageMetrics,
    pub functions: CoverageMetrics,
    pub files: Vec<FileCoverageEntry>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestSummary {
    pub total: i32,
    pub passed: i32,
    pub failed: i32,
    pub skipped: i32,
    pub duration_ms: f64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestTest {
    pub name: String,
    /// Full suite-qualified name. Same value as `name` today, because
    /// `TestEvent.name` already holds the parser's full name.
    pub full_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suite: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    pub status: String,
    pub duration_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_count: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flaky: Option<bool>,
    /// The Playwright project. The server strips the matching ` [variant]` suffix from the name before keying.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

/// The file and name the cloud keys a test on: without the package folder `gaffer test`
/// put in front of them locally, so every upload path keeps one key per test (GAF-1079).
pub fn cloud_identity(t: &TestEvent) -> (Option<String>, String) {
    let Some(package) = t.package.as_deref() else {
        return (t.file_path.clone(), t.name.clone());
    };
    // A test with no file carries its package in front of its name instead (GAF-1096).
    let Some(file) = t.file_path.as_deref() else {
        let name = t.name.strip_prefix(package).and_then(|n| n.strip_prefix(" > ")).unwrap_or(&t.name);
        return (None, name.to_string());
    };
    let Some(short) = file.strip_prefix(package).and_then(|f| f.strip_prefix('/')) else {
        return (t.file_path.clone(), t.name.clone());
    };
    let name = match t.name.strip_prefix(file) {
        Some(rest) => format!("{short}{rest}"),
        // A pytest module named from the repository root (GAF-1106) goes back to the package's own.
        None => t.name.strip_prefix(&format!("{}.", package.replace('/', "."))).filter(|_| file.ends_with(".py")).unwrap_or(&t.name).to_string(),
    };
    (Some(short.to_string()), name)
}

/// `verdicts` with each prefixed test's local `(file_path, name)` added beside the key it was sent under.
pub fn local_verdicts(mut verdicts: ServerVerdicts, tests: &[TestEvent]) -> ServerVerdicts {
    for t in tests.iter().filter(|t| t.package.is_some()) {
        let (file, name) = cloud_identity(t);
        if let Some(v) = verdicts.get(&(file.unwrap_or_default(), name)).cloned() {
            verdicts.insert((t.file_path.clone().unwrap_or_default(), t.name.clone()), v);
        }
    }
    verdicts
}

/// Build an IngestPayload from a completed run's data in the database. `ci` is not
/// stored on the run: it is captured by the `gaffer test` process and lives on in
/// the serialized payload, which is what a later `gaffer sync` sends.
pub fn build_ingest_payload(
    db: &Database,
    run_id: &str,
    summary: &crate::types::RunSummary,
    ci: CiContext,
) -> Result<IngestPayload, String> {
    let (branch, commit_sha, ci_provider, framework, started_at, finished_at_opt) = db
        .get_run_metadata(run_id)
        .map_err(|e| format!("Failed to get run metadata: {}", e))?;

    let finished_at = finished_at_opt.ok_or("Run has no finished_at timestamp")?;

    let tests = db
        .get_test_executions_for_run(run_id)
        .map_err(|e| format!("Failed to get test executions: {}", e))?;

    let ingest_tests: Vec<IngestTest> = tests
        .into_iter()
        .map(|t| {
            let (file_path, name) = cloud_identity(&t);
            IngestTest {
                full_name: name.clone(),
                name,
                suite: t.suite,
                line: t.line,
                status: t.status,
                duration_ms: t.duration,
                file_path,
                error: t.error,
                retry_count: t.retry_count,
                flaky: t.flaky,
                variant: t.variant,
            }
        })
        .collect();

    // Build optional coverage payload
    let coverage = match db.get_coverage_for_run(run_id) {
        Ok(Some(cov)) => {
            // Try to load per-file data
            let files: Vec<FileCoverageEntry> = match db.get_coverage_files_json(run_id) {
                Ok(Some(json)) => match serde_json::from_str(&json) {
                    Ok(f) => f,
                    Err(e) => {
                        eprintln!("[gaffer] Warning: failed to deserialize coverage files: {}", e);
                        Vec::new()
                    }
                },
                Ok(None) => Vec::new(),
                Err(e) => {
                    eprintln!("[gaffer] Warning: failed to read coverage files from db: {}", e);
                    Vec::new()
                }
            };

            Some(IngestCoverage {
                format: cov.format,
                lines: cov.lines,
                branches: cov.branches,
                functions: cov.functions,
                files,
            })
        }
        Ok(None) => None,
        Err(e) => {
            eprintln!("[gaffer] Warning: failed to read coverage for run {}: {}", run_id, e);
            None
        }
    };

    Ok(IngestPayload {
        run_id: run_id.to_string(),
        framework,
        branch,
        commit_sha,
        ci_provider,
        ci,
        started_at,
        finished_at,
        summary: IngestSummary {
            total: summary.total,
            passed: summary.passed,
            failed: summary.failed,
            skipped: summary.skipped,
            duration_ms: summary.duration,
        },
        tests: ingest_tests,
        coverage,
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IngestResponse {
    upload_session_id: String,
    project_id: Option<String>,
    #[serde(default)]
    project_name: Option<String>,
    /// The report this upload creates (GAF-795). Absent on older servers.
    #[serde(default)]
    report_id: Option<String>,
}

/// The upload already succeeded by the time this runs, so a body that can't
/// be read as a link (an older server sends no `projectId`) yields `None`.
fn dashboard_url_from_response(api_url: Option<&str>, body: &str) -> Option<String> {
    let response: IngestResponse = serde_json::from_str(body).ok()?;
    let project_id = response.project_id?;
    Some(dashboard_session_url(api_url, &project_id, &response.upload_session_id))
}

/// The report a synced run creates, when the server names it and its project.
fn synced_report_from_response(run_id: &str, body: &str) -> Option<SyncedReport> {
    let response: IngestResponse = serde_json::from_str(body).ok()?;
    Some(SyncedReport {
        run_id: run_id.to_string(),
        project_id: response.project_id?,
        project_name: response.project_name,
        report_id: response.report_id?,
    })
}

/// How long `gaffer test` waits in all for the server's failure labels (GAF-783).
const VERDICT_WAIT: std::time::Duration = std::time::Duration::from_secs(20);
/// The first wait between polls; each later wait doubles, up to `VERDICT_MAX_DELAY`.
const VERDICT_FIRST_DELAY: std::time::Duration = std::time::Duration::from_millis(500);
const VERDICT_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(4);

/// The waits between polls for the server's labels: 0.5, 1, 2, 4, 4, 4 and 4
/// seconds, stopping before the total passes `VERDICT_WAIT`. That is 8 requests,
/// the last 19.5 s after the first.
pub fn verdict_poll_delays() -> Vec<std::time::Duration> {
    let mut delays = Vec::new();
    let mut next = VERDICT_FIRST_DELAY;
    let mut total = std::time::Duration::ZERO;
    while total + next <= VERDICT_WAIT {
        delays.push(next);
        total += next;
        next = (next * 2).min(VERDICT_MAX_DELAY);
    }
    delays
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunDetails {
    tests: Vec<RunDetailsTest>,
    #[serde(default)]
    verdicts_ready: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunDetailsTest {
    name: String,
    file_path: Option<String>,
    #[serde(default)]
    failure_label: Option<String>,
    #[serde(default)]
    failing_since: Option<ServerFailingSince>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerFailingSince {
    commit_sha: String,
    report_id: String,
}

/// Server labels keyed by `(file_path or "", name)`: the name and path the CLI sent.
pub type ServerVerdicts = std::collections::HashMap<(String, String), Verdict>;

fn verdicts_from_details(tests: Vec<RunDetailsTest>, computed_at: &str) -> ServerVerdicts {
    tests
        .into_iter()
        .filter_map(|t| {
            let label = t.failure_label?;
            let verdict = Verdict {
                label,
                source: "server".to_string(),
                failing_since: t.failing_since.map(|f| FailingSince { commit_sha: f.commit_sha, report_id: f.report_id }),
                computed_at: Some(computed_at.to_string()),
            };
            Some(((t.file_path.unwrap_or_default(), t.name), verdict))
        })
        .collect()
}

/// Read the failure labels the server wrote for a synced run, polling once
/// more after each of `delays` (`verdict_poll_delays()` outside tests).
///
/// The run is created by a queue consumer a few seconds after ingest, so a 404
/// means "not yet". Any other error, or the delays running out, returns what was
/// read so far (often nothing): the caller keeps its local labels for the rest.
pub fn fetch_server_verdicts(
    token: &str,
    api_url: Option<&str>,
    report: &SyncedReport,
    delays: &[std::time::Duration],
) -> ServerVerdicts {
    let base_url = api_url.unwrap_or(DEFAULT_API_URL).trim_end_matches('/');
    // shortcut: one page of 500 failed tests; page through `pagination.hasMore` if a run ever has more.
    let url = format!(
        "{}/api/v1/user/projects/{}/test-runs/{}/details?status=failed&limit=500",
        base_url, report.project_id, report.report_id
    );
    // Slow requests count against the same budget as the waits.
    let deadline = std::time::Instant::now() + VERDICT_WAIT;
    let mut delays = delays.iter();
    let mut verdicts = ServerVerdicts::new();
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return verdicts;
        }
        let config = ureq::config::Config::builder()
            .timeout_global(Some(remaining))
            .http_status_as_error(false)
            .build();
        let response = ureq::Agent::new_with_config(config)
            .get(&url)
            .header("X-API-Key", token)
            .call();
        match response {
            Ok(response) if response.status() == 200 => {
                let body = response.into_body().read_to_string().unwrap_or_default();
                let Ok(details) = serde_json::from_str::<RunDetails>(&body) else {
                    return verdicts;
                };
                let computed_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                verdicts = verdicts_from_details(details.tests, &computed_at);
                if details.verdicts_ready {
                    return verdicts;
                }
            }
            Ok(response) if response.status() == 404 => {}
            _ => return verdicts,
        }
        let Some(&delay) = delays.next() else {
            return verdicts;
        };
        if delay >= deadline.saturating_duration_since(std::time::Instant::now()) {
            return verdicts;
        }
        std::thread::sleep(delay);
    }
}

/// Attempt to sync all pending uploads to the Gaffer dashboard.
pub fn try_sync(db: &Database, token: &str, api_url: Option<&str>) -> SyncResult {
    let base_url = api_url.unwrap_or(DEFAULT_API_URL).trim_end_matches('/');
    let url = format!("{}/api/v1/ingest", base_url);

    let pending = match db.get_pending_uploads(MAX_ATTEMPTS) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[gaffer] Failed to read pending uploads: {}", e);
            return SyncResult {
                synced: 0,
                failed: 1,
                dashboard_urls: Vec::new(),
                unmarked: 0,
                rate_limited: 0,
                unsaved: false,
                reports: Vec::new(),
            };
        }
    };

    let mut result = SyncResult {
        synced: 0,
        failed: 0,
        dashboard_urls: Vec::new(),
        unmarked: 0,
        rate_limited: 0,
        unsaved: false,
        reports: Vec::new(),
    };

    // 30-second timeout prevents sync from hanging indefinitely
    let config = ureq::config::Config::builder()
        .timeout_global(Some(std::time::Duration::from_secs(30)))
        // A 4xx/5xx comes back as Ok, so the failure branch can record the server's body.
        .http_status_as_error(false)
        .build();
    let agent = ureq::Agent::new_with_config(config);

    let payload_count = pending.len();
    let sync_start = std::time::Instant::now();

    for (i, upload) in pending.into_iter().enumerate() {
        let payload_bytes = upload.payload.len();
        let req_start = std::time::Instant::now();

        let request = agent
            .post(&url)
            .header("X-API-Key", token)
            .header("Content-Type", "application/json")
            .header("Idempotency-Key", &upload.run_id);

        match request.send(upload.payload.as_bytes()) {
            Ok(response) => {
                let elapsed = req_start.elapsed();
                let status = response.status();
                if status == 201 || status == 202 {
                    eprintln!(
                        "[gaffer] Synced run {} ({}/{}, {}KB in {:.1}s)",
                        upload.run_id, i + 1, payload_count,
                        payload_bytes / 1024, elapsed.as_secs_f64()
                    );
                    // The server has the run now: never count it as failed. One retry,
                    // because a row left behind is sent again by the next sync.
                    let marked = db
                        .mark_synced(upload.id, &upload.run_id)
                        .or_else(|_| db.mark_synced(upload.id, &upload.run_id));
                    if let Err(e) = marked {
                        eprintln!(
                            "[gaffer] Run {} uploaded, but marking it synced locally failed: {}. The next sync may send it again.",
                            upload.run_id, e
                        );
                        result.unmarked += 1;
                    }
                    result.synced += 1;
                    let body = response.into_body().read_to_string().unwrap_or_default();
                    result.dashboard_urls.extend(dashboard_url_from_response(api_url, &body));
                    result.reports.extend(synced_report_from_response(&upload.run_id, &body));
                } else if status == 429 {
                    // Not a failed attempt: leave this run and the rest queued for the next sync (GAF-962).
                    result.rate_limited = (payload_count - i) as u32;
                    break;
                } else {
                    let body = match response.into_body().read_to_string() {
                        Ok(b) => b,
                        Err(read_err) => format!("<failed to read response body: {}>", read_err),
                    };
                    let error = format!("HTTP {} ({:.1}s): {}", status, elapsed.as_secs_f64(), body);
                    eprintln!("[gaffer] Sync failed for run {}: {}", upload.run_id, error);
                    if let Err(db_err) = db.record_sync_failure(upload.id, &error) {
                        eprintln!("[gaffer] Failed to record sync failure for upload {}: {}", upload.id, db_err);
                    }
                    result.failed += 1;
                }
            }
            Err(e) => {
                let elapsed = req_start.elapsed();
                let error = format!("{} ({:.1}s)", e, elapsed.as_secs_f64());
                eprintln!("[gaffer] Sync failed for run {}: {}", upload.run_id, error);
                if let Err(db_err) = db.record_sync_failure(upload.id, &error) {
                    eprintln!("[gaffer] Failed to record sync failure for upload {}: {}", upload.id, db_err);
                }
                result.failed += 1;
            }
        }
    }

    if payload_count > 0 {
        eprintln!(
            "[gaffer] Sync complete: {} synced, {} failed in {:.1}s",
            result.synced, result.failed, sync_start.elapsed().as_secs_f64()
        );
    }

    result
}

/// Read one whole request, head and `Content-Length` body. Closing a socket with
/// bytes unread sends a reset, and macOS then fails the client's next socket
/// option call (ureq sets a timeout before every read and write) with EINVAL (GAF-1034).
#[cfg(test)]
fn read_request(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read;
    let mut request = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
            let body_len: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            if request.len() >= end + 4 + body_len {
                break;
            }
        }
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => request.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8_lossy(&request).into_owned()
}

/// Serve `responses` in order, one per connection: `(status line, JSON body)`.
#[cfg(test)]
pub(crate) fn mock_server(responses: Vec<(&'static str, String)>) -> String {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for (status_line, body) in responses {
            let Ok((mut stream, _)) = listener.accept() else { return };
            read_request(&mut stream);
            let response = format!(
                "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    format!("http://{addr}")
}

/// A v1 run details page in the shape `details.get.ts` returns (GAF-777), for
/// a run of three failures; `ready` sets `verdictsReady` and whether labels are written.
#[cfg(test)]
pub(crate) fn details_body(ready: bool) -> String {
    let (new, main) = if ready {
        (r#""failureLabel":"new","recentlyFlaky":false"#,
         r#""failureLabel":"failing_on_main","failingSince":{"commitSha":"def4567890","reportId":"rpt_0"},"recentlyFlaky":false"#)
    } else {
        (r#""failureLabel":null"#, r#""failureLabel":null"#)
    };
    format!(
        r#"{{"testRunId":"rpt_1","commitSha":"abc","branch":"feat","framework":"cli","createdAt":"2026-12-02T12:00:00.000Z","summary":{{"passed":0,"failed":3,"skipped":0,"flaky":0,"total":3,"passRate":0}},"tests":[{{"name":"adds","fullName":"adds","status":"failed","durationMs":3,"filePath":"src/math.test.ts","line":null,"error":"boom","errorStack":null,"testKey":"k1",{new}}},{{"name":"logs in [chromium]","fullName":"logs in [chromium]","status":"failed","durationMs":5,"filePath":"e2e/login.spec.ts","line":null,"error":"boom","errorStack":null,"testKey":"k2",{main}}},{{"name":"no key","fullName":"no key","status":"failed","durationMs":1,"filePath":null,"line":null,"error":null,"errorStack":null,"failureLabel":null}}],"verdictsReady":{ready},"pagination":{{"total":3,"limit":500,"offset":0,"hasMore":false}}}}"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{RunMetadata, RunSummary, TestEvent, status};
    use tempfile::TempDir;

    fn test_db() -> (Database, TempDir) {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("data.db");
        let db = Database::open(&db_path).unwrap();
        (db, dir)
    }

    /// Serve one request with `status_line`, handing the raw request back.
    fn mock_ingest(status_line: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            tx.send(read_request(&mut stream)).unwrap();
            let body = r#"{"uploadSessionId":"upl_1"}"#;
            let response = format!(
                "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        (format!("http://{addr}"), rx)
    }

    fn db_with_pending_upload() -> (Database, TempDir) {
        let (db, dir) = test_db();
        let metadata = RunMetadata {
            branch: None,
            commit: None,
            ci_provider: None,
            framework: "vitest".to_string(),
            dirty: None,
        };
        db.insert_run("run-1", &metadata, "2026-02-22T10:00:00Z").unwrap();
        db.insert_pending_upload("run-1", r#"{"runId":"run-1"}"#).unwrap();
        (db, dir)
    }

    fn report() -> SyncedReport {
        SyncedReport { run_id: "run-1".into(), project_id: "prj_1".into(), project_name: None, report_id: "rpt_1".into() }
    }

    #[test]
    fn fetch_server_verdicts_waits_through_a_404_until_labels_are_ready() {
        let base = mock_server(vec![
            ("HTTP/1.1 404 Not Found", r#"{"error":{"code":"NOT_FOUND"}}"#.to_string()),
            ("HTTP/1.1 200 OK", details_body(false)),
            ("HTTP/1.1 200 OK", details_body(true)),
        ]);

        let verdicts = fetch_server_verdicts("gfr_test", Some(&base), &report(), &no_waits(2));

        assert_eq!(verdicts.len(), 2);
        let new = &verdicts[&("src/math.test.ts".to_string(), "adds".to_string())];
        assert_eq!((new.label.as_str(), new.source.as_str(), &new.failing_since), ("new", "server", &None));
        assert!(new.computed_at.is_some());
        // Matched by the name the CLI sent, Playwright project suffix included.
        let main = &verdicts[&("e2e/login.spec.ts".to_string(), "logs in [chromium]".to_string())];
        assert_eq!(main.label, "failing_on_main");
        assert_eq!(main.failing_since, Some(FailingSince { commit_sha: "def4567890".into(), report_id: "rpt_0".into() }));
    }

    /// `n` zero-length waits, so a poll test makes `n + 1` requests without sleeping.
    fn no_waits(n: usize) -> Vec<std::time::Duration> {
        vec![std::time::Duration::ZERO; n]
    }

    #[test]
    fn verdict_poll_delays_back_off_from_half_a_second_to_four_within_twenty() {
        let ms: Vec<u128> = verdict_poll_delays().iter().map(|d| d.as_millis()).collect();
        assert_eq!(ms, vec![500, 1000, 2000, 4000, 4000, 4000, 4000]);
        assert!(ms.iter().sum::<u128>() <= VERDICT_WAIT.as_millis());
    }

    #[test]
    fn fetch_server_verdicts_gives_up_when_the_run_never_appears() {
        let not_found = || ("HTTP/1.1 404 Not Found", r#"{"error":{"code":"NOT_FOUND"}}"#.to_string());
        // A fourth response would be read only if the poller ignored its last delay.
        let base = mock_server(vec![not_found(), not_found(), not_found(), ("HTTP/1.1 200 OK", details_body(true))]);

        let verdicts = fetch_server_verdicts("gfr_test", Some(&base), &report(), &no_waits(2));

        assert!(verdicts.is_empty());
    }

    #[test]
    fn fetch_server_verdicts_returns_nothing_on_a_rejected_token() {
        let base = mock_server(vec![("HTTP/1.1 401 Unauthorized", "{}".to_string())]);
        let verdicts = fetch_server_verdicts("gfr_test", Some(&base), &report(), &no_waits(2));
        assert!(verdicts.is_empty());
    }

    #[test]
    fn synced_report_needs_the_report_id_an_older_server_does_not_send() {
        let old = r#"{"uploadSessionId":"upl_1","projectId":"prj_1"}"#;
        assert_eq!(synced_report_from_response("run-1", old), None);
        let new = r#"{"uploadSessionId":"upl_1","projectId":"prj_1","reportId":"rpt_1","verdicts":null,"verdictsComputedAt":null}"#;
        assert_eq!(synced_report_from_response("run-1", new), Some(report()));
    }

    #[test]
    fn synced_report_reads_the_project_name_when_the_server_sends_it() {
        let body = r#"{"uploadSessionId":"upl_1","projectId":"prj_1","projectName":"web-app","reportId":"rpt_1","verdicts":null,"verdictsComputedAt":null}"#;
        let expected = SyncedReport { project_name: Some("web-app".into()), ..report() };
        assert_eq!(synced_report_from_response("run-1", body), Some(expected));
    }

    #[test]
    fn try_sync_records_the_report_each_run_creates() {
        let (db, _dir) = db_with_pending_upload();
        let body = r#"{"uploadSessionId":"upl_1","projectId":"prj_1","reportId":"rpt_1","verdicts":null,"verdictsComputedAt":null}"#;
        let base = mock_server(vec![("HTTP/1.1 202 Accepted", body.to_string())]);

        let result = try_sync(&db, "gfr_test", Some(&base));

        assert_eq!(result.reports, vec![report()]);
    }

    #[test]
    fn try_sync_sends_the_run_id_as_an_idempotency_key() {
        let (db, _dir) = db_with_pending_upload();
        let (base, requests) = mock_ingest("HTTP/1.1 202 Accepted");

        let result = try_sync(&db, "gfr_test", Some(&base));

        let request = requests.recv().unwrap().to_ascii_lowercase();
        assert!(request.contains("idempotency-key: run-1\r\n"), "{request}");
        assert_eq!((result.synced, result.failed, result.unmarked), (1, 0, 0));
        assert!(db.get_pending_uploads(MAX_ATTEMPTS).unwrap().is_empty());
    }

    #[test]
    fn a_failed_local_mark_after_the_server_accepts_is_not_a_failed_upload() {
        let (db, dir) = db_with_pending_upload();
        // A second connection makes every delete of the pending row fail.
        rusqlite::Connection::open(dir.path().join("data.db"))
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER block_mark BEFORE DELETE ON pending_uploads
                 BEGIN SELECT RAISE(ABORT, 'disk is full'); END;",
            )
            .unwrap();
        let (base, _requests) = mock_ingest("HTTP/1.1 202 Accepted");

        let result = try_sync(&db, "gfr_test", Some(&base));

        assert_eq!((result.synced, result.failed, result.unmarked), (1, 0, 1));
        // Not recorded as a send failure, so it does not burn a retry.
        assert_eq!(db.get_pending_uploads(MAX_ATTEMPTS).unwrap()[0].attempts, 0);
    }

    fn db_with_pending_uploads(n: usize) -> (Database, TempDir) {
        let (db, dir) = test_db();
        let metadata = RunMetadata {
            branch: None,
            commit: None,
            ci_provider: None,
            framework: "vitest".to_string(),
            dirty: None,
        };
        for i in 1..=n {
            let run_id = format!("run-{i}");
            db.insert_run(&run_id, &metadata, "2026-02-22T10:00:00Z").unwrap();
            db.insert_pending_upload(&run_id, &format!(r#"{{"runId":"{run_id}"}}"#)).unwrap();
        }
        (db, dir)
    }

    fn throttled() -> (&'static str, String) {
        ("HTTP/1.1 429 Too Many Requests", r#"{"statusMessage":"Too many requests"}"#.to_string())
    }

    #[test]
    fn a_429_leaves_the_whole_queue_queued_without_spending_an_attempt() {
        let (db, _dir) = db_with_pending_uploads(3);
        let (base, requests) = mock_ingest("HTTP/1.1 429 Too Many Requests");

        let result = try_sync(&db, "gfr_test", Some(&base));

        assert_eq!((result.synced, result.failed, result.rate_limited), (0, 0, 3));
        requests.recv().unwrap();
        assert!(requests.try_recv().is_err(), "only one request is sent");
        let pending = db.get_pending_uploads(MAX_ATTEMPTS).unwrap();
        assert_eq!(pending.iter().map(|p| p.attempts).collect::<Vec<_>>(), vec![0, 0, 0]);

        let accepted = || ("HTTP/1.1 202 Accepted", r#"{"uploadSessionId":"upl_1"}"#.to_string());
        let base = mock_server(vec![accepted(), accepted(), accepted()]);
        let result = try_sync(&db, "gfr_test", Some(&base));

        assert_eq!((result.synced, result.failed, result.rate_limited), (3, 0, 0));
        assert!(db.get_pending_uploads(MAX_ATTEMPTS).unwrap().is_empty());
    }

    #[test]
    fn a_run_rate_limited_more_than_max_attempts_times_stays_queued() {
        let (db, _dir) = db_with_pending_upload();
        for _ in 0..MAX_ATTEMPTS {
            let base = mock_server(vec![throttled()]);
            assert_eq!(try_sync(&db, "gfr_test", Some(&base)).rate_limited, 1);
        }
        assert_eq!(db.get_pending_uploads(MAX_ATTEMPTS).unwrap()[0].attempts, 0);
    }

    #[test]
    fn a_500_still_spends_an_attempt() {
        let (db, _dir) = db_with_pending_upload();
        let (base, _requests) = mock_ingest("HTTP/1.1 500 Internal Server Error");

        let result = try_sync(&db, "gfr_test", Some(&base));

        assert_eq!((result.synced, result.failed, result.rate_limited), (0, 1, 0));
        assert_eq!(db.get_pending_uploads(MAX_ATTEMPTS).unwrap()[0].attempts, 1);
    }

    #[test]
    fn a_rejected_sync_records_the_server_response_body() {
        let (db, dir) = db_with_pending_upload();
        let (base, _requests) = mock_ingest("HTTP/1.1 402 Payment Required");

        let result = try_sync(&db, "gfr_test", Some(&base));

        assert_eq!((result.synced, result.failed), (0, 1));
        let last_error: String = rusqlite::Connection::open(dir.path().join("data.db"))
            .unwrap()
            .query_row("SELECT last_error FROM pending_uploads", [], |row| row.get(0))
            .unwrap();
        assert!(last_error.starts_with("HTTP 402 "), "{last_error}");
        assert!(last_error.ends_with(r#": {"uploadSessionId":"upl_1"}"#), "{last_error}");
    }

    #[test]
    fn dashboard_url_from_response_uses_the_default_host() {
        let body = r#"{"uploadSessionId":"upl_1","projectId":"prj_1"}"#;
        assert_eq!(
            dashboard_url_from_response(None, body).as_deref(),
            Some("https://app.gaffer.sh/projects/prj_1/uploads/upl_1")
        );
    }

    #[test]
    fn dashboard_url_from_response_follows_an_api_url_override() {
        let body = r#"{"uploadSessionId":"upl_1","projectId":"prj_1"}"#;
        assert_eq!(
            dashboard_url_from_response(Some("http://localhost:3000"), body).as_deref(),
            Some("http://localhost:3000/projects/prj_1/uploads/upl_1")
        );
    }

    #[test]
    fn dashboard_url_from_response_is_none_when_the_server_names_no_project() {
        assert_eq!(dashboard_url_from_response(None, r#"{"uploadSessionId":"upl_1"}"#), None);
        assert_eq!(dashboard_url_from_response(None, ""), None);
    }

    #[test]
    fn build_ingest_payload_from_run() {
        let (db, _dir) = test_db();

        let metadata = RunMetadata {
            branch: Some("main".to_string()),
            commit: Some("abc123".to_string()),
            ci_provider: Some("github-actions".to_string()),
            framework: "vitest".to_string(),
            dirty: None,
        };
        db.insert_run("run-1", &metadata, "2026-02-22T10:00:00Z")
            .unwrap();

        db.insert_test(
            "run-1",
            &TestEvent {
                name: "test_a".to_string(),
                status: status::PASSED.to_string(),
                duration: 100.0,
                file_path: Some("src/a.test.ts".to_string()),
                error: None,
                error_stack: None,
                retry_count: None,
                flaky: None,
                suite: None,
                line: None,
                variant: None,
                package: None,
            },
        )
        .unwrap();

        let summary = RunSummary {
            total: 1,
            passed: 1,
            failed: 0,
            skipped: 0,
            duration: 100.0,
        };
        db.finish_run("run-1", &summary, "2026-02-22T10:01:00Z")
            .unwrap();

        let payload = build_ingest_payload(&db, "run-1", &summary, CiContext::default()).unwrap();
        assert_eq!(payload.run_id, "run-1");
        assert_eq!(payload.framework, "vitest");
        assert_eq!(payload.branch, Some("main".to_string()));
        assert_eq!(payload.tests.len(), 1);
        assert_eq!(payload.tests[0].name, "test_a");
        assert_eq!(payload.summary.total, 1);
    }

    #[test]
    fn build_ingest_payload_sends_full_name_suite_and_line() {
        let (db, _dir) = test_db();
        let metadata = RunMetadata {
            branch: None,
            commit: None,
            ci_provider: None,
            framework: "junit".to_string(),
            dirty: None,
        };
        db.insert_run("run-1", &metadata, "2026-02-22T10:00:00Z").unwrap();
        db.insert_test("run-1", &TestEvent {
            name: "tests.test_bar.TestX > test_a".to_string(),
            status: "passed".to_string(),
            duration: 1.0,
            file_path: None,
            suite: Some("tests.test_bar.TestX".to_string()),
            line: Some(7),
            error: None,
            error_stack: None,
            retry_count: None,
            flaky: None,
            variant: None,
            package: None,
        }).unwrap();
        let summary = RunSummary { total: 1, passed: 1, failed: 0, skipped: 0, duration: 1.0 };
        db.finish_run("run-1", &summary, "2026-02-22T10:00:01Z").unwrap();

        let payload = build_ingest_payload(&db, "run-1", &summary, CiContext::default()).unwrap();

        let json = serde_json::to_value(&payload).unwrap();
        let test = &json["tests"][0];
        assert_eq!(test["fullName"], "tests.test_bar.TestX > test_a");
        assert_eq!(test["suite"], "tests.test_bar.TestX");
        assert_eq!(test["line"], 7);
    }

    /// The `tests` a `gaffer test` upload sends for a Playwright JSON report.
    /// GAF-1079: a monorepo test stored under its root-relative path goes to the cloud under the
    /// package-relative path and name it had before, and a root test is sent unchanged.
    #[test]
    fn build_ingest_payload_sends_a_monorepo_test_under_its_package_path() {
        let (db, _dir) = test_db();
        let metadata = RunMetadata { branch: None, commit: None, ci_provider: None, framework: "vitest".to_string(), dirty: None };
        db.insert_run("run-1", &metadata, "2026-02-22T10:00:00Z").unwrap();
        let test = |file: &str, package: Option<&str>| TestEvent {
            name: format!("{file} > math > adds"),
            status: status::PASSED.to_string(),
            duration: 1.0,
            file_path: Some(file.to_string()),
            suite: None,
            line: None,
            error: None,
            error_stack: None,
            retry_count: None,
            flaky: None,
            variant: None,
            package: package.map(str::to_string),
        };
        db.insert_test("run-1", &test("packages/a/src/math.test.ts", Some("packages/a"))).unwrap();
        db.insert_test("run-1", &test("src/root.test.ts", None)).unwrap();
        let summary = RunSummary { total: 2, passed: 2, failed: 0, skipped: 0, duration: 2.0 };
        db.finish_run("run-1", &summary, "2026-02-22T10:01:00Z").unwrap();

        let payload = build_ingest_payload(&db, "run-1", &summary, CiContext::default()).unwrap();
        let sent: Vec<_> = payload.tests.iter().map(|t| (t.file_path.as_deref(), t.name.as_str(), t.full_name.as_str())).collect();
        assert_eq!(
            sent,
            [
                (Some("src/math.test.ts"), "src/math.test.ts > math > adds", "src/math.test.ts > math > adds"),
                (Some("src/root.test.ts"), "src/root.test.ts > math > adds", "src/root.test.ts > math > adds"),
            ]
        );
    }

    #[test]
    fn a_server_label_sent_under_the_package_path_reaches_the_local_test() {
        let verdict = Verdict { label: "new".to_string(), source: "server".to_string(), failing_since: None, computed_at: None };
        let sent = ("src/m.test.ts".to_string(), "src/m.test.ts > adds".to_string());
        let verdicts = ServerVerdicts::from([(sent.clone(), verdict)]);
        let local = TestEvent {
            name: "packages/a/src/m.test.ts > adds".to_string(),
            status: status::FAILED.to_string(),
            duration: 1.0,
            file_path: Some("packages/a/src/m.test.ts".to_string()),
            suite: None,
            line: None,
            error: None,
            error_stack: None,
            retry_count: None,
            flaky: None,
            variant: None,
            package: Some("packages/a".to_string()),
        };
        let mapped = local_verdicts(verdicts, &[local]);
        assert!(mapped.contains_key(&sent));
        assert_eq!(mapped[&("packages/a/src/m.test.ts".to_string(), "packages/a/src/m.test.ts > adds".to_string())].label, "new");
    }

    fn playwright_ingest_tests(report: &str) -> serde_json::Value {
        let (db, _dir) = test_db();
        let metadata = RunMetadata { branch: None, commit: None, ci_provider: None, framework: "playwright".to_string(), dirty: None };
        db.insert_run("run-1", &metadata, "2026-02-22T10:00:00Z").unwrap();
        let parsed = crate::parsers::parse_report(std::path::Path::new("results.json"), report).unwrap();
        for test in &parsed.tests {
            db.insert_test("run-1", test).unwrap();
        }
        let summary = RunSummary { total: 0, passed: 0, failed: 0, skipped: 0, duration: 0.0 };
        db.finish_run("run-1", &summary, "2026-02-22T10:00:01Z").unwrap();
        let payload = build_ingest_payload(&db, "run-1", &summary, CiContext::default()).unwrap();
        serde_json::to_value(&payload).unwrap()["tests"].clone()
    }

    /// The dashboard's `test-key.spec.ts` reads the same fixtures, so CLI and file uploads share a key (GAF-800).
    #[test]
    fn build_ingest_payload_sends_the_playwright_project_as_variant() {
        for projects in ["one", "two"] {
            let report = std::fs::read_to_string(format!(
                "{}/../gaffer-parsers/tests/fixtures/playwright-json-variant-{projects}-project.json",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap();
            let expected: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(format!(
                    "{}/tests/fixtures/ingest-playwright-variant-{projects}-project.json",
                    env!("CARGO_MANIFEST_DIR")
                ))
                .unwrap(),
            )
            .unwrap();
            assert_eq!(playwright_ingest_tests(&report), expected, "{projects} project(s)");
        }
    }

    #[test]
    fn build_ingest_payload_fails_without_finished_at() {
        let (db, _dir) = test_db();

        let metadata = RunMetadata {
            branch: None,
            commit: None,
            ci_provider: None,
            framework: "vitest".to_string(),
            dirty: None,
        };
        db.insert_run("run-1", &metadata, "2026-02-22T10:00:00Z")
            .unwrap();

        let summary = RunSummary {
            total: 0,
            passed: 0,
            failed: 0,
            skipped: 0,
            duration: 0.0,
        };

        let result = build_ingest_payload(&db, "run-1", &summary, CiContext::default());
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("finished_at"));
    }

    #[test]
    fn ingest_payload_serializes_to_camel_case() {
        let payload = IngestPayload {
            run_id: "test-uuid".to_string(),
            framework: "vitest".to_string(),
            branch: Some("main".to_string()),
            commit_sha: None,
            ci_provider: None,
            ci: CiContext::default(),
            started_at: "2026-02-22T10:00:00Z".to_string(),
            finished_at: "2026-02-22T10:01:00Z".to_string(),
            summary: IngestSummary {
                total: 1,
                passed: 1,
                failed: 0,
                skipped: 0,
                duration_ms: 100.0,
            },
            tests: vec![IngestTest {
                name: "test_a".to_string(),
                status: "passed".to_string(),
                duration_ms: 100.0,
                file_path: Some("src/a.test.ts".to_string()),
                error: None,
                retry_count: None,
                flaky: None,
                full_name: "test_a".to_string(),
                suite: None,
                line: None,
                variant: None,
            }],
            coverage: None,
        };

        let json = serde_json::to_string(&payload).unwrap();
        // Verify camelCase serialization
        assert!(json.contains("\"runId\""));
        assert!(json.contains("\"startedAt\""));
        assert!(json.contains("\"durationMs\""));
        assert!(json.contains("\"filePath\""));
        // Verify skip_serializing_if works
        assert!(!json.contains("\"commitSha\""));
        assert!(!json.contains("\"ciProvider\""));
        assert!(!json.contains("\"coverage\""));
        // An unknown CI field is left out, never sent as null: the ingest API rejects null.
        for key in ["prNumber", "ciRunId", "ciRunAttempt", "ciJobKey", "shard", "null"] {
            assert!(!json.contains(key), "{key} in {json}");
        }
    }

    #[test]
    fn ci_context_sits_at_the_top_level_of_the_payload() {
        let (db, _dir) = db_with_pending_upload();
        let summary = RunSummary { total: 0, passed: 0, failed: 0, skipped: 0, duration: 0.0 };
        db.finish_run("run-1", &summary, "2026-02-22T10:01:00Z").unwrap();
        let ci = CiContext {
            pr_number: Some(42),
            ci_run_id: Some("9001".to_string()),
            ci_run_attempt: Some(2),
            ci_job_key: Some("job-7".to_string()),
            shard: Some("2/4".to_string()),
        };

        let payload = build_ingest_payload(&db, "run-1", &summary, ci).unwrap();

        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["prNumber"], 42);
        assert_eq!(json["ciRunId"], "9001");
        assert_eq!(json["ciRunAttempt"], 2);
        assert_eq!(json["ciJobKey"], "job-7");
        assert_eq!(json["shard"], "2/4");
    }

    #[test]
    fn ingest_payload_includes_coverage_when_present() {
        let (db, _dir) = test_db();

        let metadata = RunMetadata {
            branch: Some("main".to_string()),
            commit: Some("abc123".to_string()),
            ci_provider: None,
            framework: "vitest".to_string(),
            dirty: None,
        };
        db.insert_run("run-1", &metadata, "2026-02-22T10:00:00Z").unwrap();
        db.insert_test("run-1", &TestEvent {
            name: "test_a".to_string(),
            status: status::PASSED.to_string(),
            duration: 100.0,
            file_path: Some("src/a.test.ts".to_string()),
            error: None,
            error_stack: None,
            retry_count: None,
            flaky: None,
            suite: None,
            line: None,
            variant: None,
            package: None,
        }).unwrap();

        let summary = RunSummary { total: 1, passed: 1, failed: 0, skipped: 0, duration: 100.0 };
        db.finish_run("run-1", &summary, "2026-02-22T10:01:00Z").unwrap();

        // Record coverage
        use crate::types::{CoverageMetrics, CoverageSummary};
        let cov = CoverageSummary {
            format: "lcov".to_string(),
            lines: CoverageMetrics { covered: 80, total: 100 },
            branches: CoverageMetrics { covered: 20, total: 30 },
            functions: CoverageMetrics { covered: 15, total: 20 },
        };
        db.record_coverage("run-1", &cov).unwrap();

        let payload = build_ingest_payload(&db, "run-1", &summary, CiContext::default()).unwrap();
        assert!(payload.coverage.is_some());
        let coverage = payload.coverage.unwrap();
        assert_eq!(coverage.format, "lcov");
        assert_eq!(coverage.lines.covered, 80);
        assert_eq!(coverage.lines.total, 100);
        assert_eq!(coverage.branches.covered, 20);
        assert_eq!(coverage.functions.covered, 15);
    }
}
