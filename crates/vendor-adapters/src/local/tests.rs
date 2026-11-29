//! The `local` catalog against test engines: HTTP servers on `127.0.0.1:0` in a thread. No test
//! reaches a real engine: every test points both engines at a test server or a closed port.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use super::*;

/// The steps of one answer: wait, then write these bytes.
type Reply = Vec<(Duration, Vec<u8>)>;

/// A test engine. It answers every request with `reply(request line)`, one at a time, and keeps
/// the request lines and the header lines (lowercase).
struct TestEngine {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
    headers: Arc<Mutex<Vec<Vec<String>>>>,
}

impl TestEngine {
    fn start(reply: impl Fn(&str) -> Reply + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let headers = Arc::new(Mutex::new(Vec::new()));
        let seen_headers = Arc::clone(&headers);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                // Read the rest of the request head.
                let mut head = Vec::new();
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                    head.push(line.trim_end().to_ascii_lowercase());
                    line.clear();
                }
                let request_line = request_line.trim_end().to_owned();
                seen.lock().unwrap().push(request_line.clone());
                seen_headers.lock().unwrap().push(head);
                for (delay, bytes) in reply(&request_line) {
                    thread::sleep(delay);
                    if stream.write_all(&bytes).is_err() {
                        break;
                    }
                }
            }
        });
        Self {
            port,
            requests,
            headers,
        }
    }

    /// An engine that answers 200 with `body`.
    fn json(body: &str) -> Self {
        let body = body.to_owned();
        Self::start(move |_| ok(&body))
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    /// The header lines of each request, lowercase.
    fn headers(&self) -> Vec<Vec<String>> {
        self.headers.lock().unwrap().clone()
    }
}

fn response(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut bytes = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn ok(body: &str) -> Reply {
    vec![(
        Duration::ZERO,
        response(
            "200 OK",
            "Content-Type: application/json\r\n",
            body.as_bytes(),
        ),
    )]
}

/// A port with nothing listening on it.
fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

type Env = Box<dyn Fn(&str) -> Option<OsString> + Send + Sync>;

/// Settings that point Ollama and Lemonade at these loopback ports.
fn engines_at(ollama: u16, lemonade: u16) -> Env {
    settings(vec![
        ("OLLAMA_HOST", format!("127.0.0.1:{ollama}")),
        ("FL_LEMONADE_HOST", "127.0.0.1".to_owned()),
        ("FL_LEMONADE_PORT", lemonade.to_string()),
    ])
}

fn settings(pairs: Vec<(&'static str, String)>) -> Env {
    Box::new(move |key: &str| {
        pairs
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| OsString::from(v))
    })
}

fn catalog_with(env: &Env, within: Duration) -> Result<VendorCatalog, VendorAdapterError> {
    let cx = CatalogContext::new(None, env.as_ref(), Instant::now() + within);
    LocalCatalogAdapter.catalog(&cx)
}

fn far() -> Duration {
    Duration::from_secs(10)
}

fn ids(catalog: &VendorCatalog) -> Vec<&str> {
    catalog.models.iter().map(|m| m.id.as_str()).collect()
}

fn reason(error: &VendorAdapterError) -> &str {
    match error {
        VendorAdapterError::InvalidConfig { reason, .. }
        | VendorAdapterError::Protocol { reason, .. }
        | VendorAdapterError::Transport { reason, .. } => reason,
        other => panic!("unexpected error {other:?}"),
    }
}

const OLLAMA_TAGS: &str = r#"{"models":[
    {"name":"qwen3:8b","model":"qwen3:8b","size":5200000000},
    {"name":"llama3.2:latest","model":"llama3.2:latest"}
]}"#;

const LEMONADE_MODELS: &str = r#"{"object":"list","data":[
    {"id":"Qwen3-8B-GGUF","labels":["reasoning"],"downloaded":true},
    {"id":"Anima-Turbo","labels":["image"],"downloaded":true}
]}"#;

#[test]
fn both_engines_are_merged_in_a_fixed_order_and_validate() {
    let ollama = TestEngine::json(OLLAMA_TAGS);
    let lemonade = TestEngine::json(LEMONADE_MODELS);
    let env = engines_at(ollama.port, lemonade.port);

    let before = SystemTime::now();
    let catalog = catalog_with(&env, far()).unwrap();
    let after = SystemTime::now();
    catalog.validate().unwrap();
    assert_eq!(
        ids(&catalog),
        [
            "ollama:llama3.2:latest",
            "ollama:qwen3:8b",
            "lemonade:Qwen3-8B-GGUF"
        ]
    );
    let labels: Vec<_> = catalog
        .models
        .iter()
        .map(|m| m.label.as_deref().unwrap())
        .collect();
    assert_eq!(
        labels,
        [
            "llama3.2:latest (Ollama)",
            "qwen3:8b (Ollama)",
            "Qwen3-8B-GGUF (Lemonade)"
        ]
    );
    for model in &catalog.models {
        assert!(!model.is_default);
        assert!(model.efforts.is_empty() && model.default_effort.is_none());
        assert!(!model.effort_required);
        assert_eq!(model.context_window, None);
    }
    assert_eq!(catalog.models_source.source, CatalogSource::Live);
    assert_eq!(catalog.models_source.max_age, Some(Duration::from_secs(60)));
    let observed = catalog.models_source.observed_at.unwrap();
    assert!(before <= observed && observed <= after);
    assert_eq!(catalog.permission_modes, permission_modes());
    assert_eq!(catalog.permission_source, Provenance::built_in());

    // The engines' own order does not matter: a second call lists the same ids.
    assert_eq!(ids(&catalog_with(&env, far()).unwrap()), ids(&catalog));
    assert_eq!(ollama.requests()[0], "GET /api/tags HTTP/1.1");
    assert_eq!(lemonade.requests()[0], "GET /v1/models HTTP/1.1");
}

#[test]
fn an_engine_that_is_down_is_skipped_and_not_counted_as_failed() {
    let ollama = TestEngine::json(OLLAMA_TAGS);
    let env = engines_at(ollama.port, closed_port());
    let cx = CatalogContext::new(None, env.as_ref(), Instant::now() + far());
    let probe = probe(&cx).unwrap();
    assert_eq!(probe.down(), 1);
    assert_eq!(probe.outcomes[1], (Engine::Lemonade, EngineOutcome::Down));

    let (catalog, report) = assembled(&env).unwrap();
    assert_eq!(ids(&catalog), ["ollama:llama3.2:latest", "ollama:qwen3:8b"]);
    assert_eq!(report.failed_engines, 0);
    assert_eq!(crate::catalog_common::report_summary(&report), None);
}

/// With no engine running, the answer is a valid, empty live list with a maximum age, so the
/// Hub asks again later and sees an engine that starts.
#[test]
fn no_engine_running_is_an_empty_live_list() {
    let env = engines_at(closed_port(), closed_port());
    let (_, report) = assembled(&env).unwrap();
    assert_eq!(report.failed_engines, 0);
    let catalog = catalog_with(&env, far()).unwrap();
    catalog.validate().unwrap();
    assert!(catalog.models.is_empty());
    assert_eq!(catalog.models_source.source, CatalogSource::Live);
    assert_eq!(catalog.models_source.max_age, Some(LIVE_MAX_AGE));
    assert_eq!(catalog.permission_modes, permission_modes());
}

/// The probe and the catalog with the report of what was left out.
fn assembled(env: &Env) -> Result<(VendorCatalog, ParseReport), VendorAdapterError> {
    let cx = CatalogContext::new(None, env.as_ref(), Instant::now() + far());
    LocalCatalogAdapter::assemble(probe(&cx).unwrap())
}

/// A slow engine is cut off at 500 ms (or the context deadline, when sooner); the other
/// engine's models are served, and the slow engine is counted as failed. A stalled body counts
/// as slow too.
#[test]
fn a_slow_engine_is_cut_off_and_counted() {
    let stall = Duration::from_secs(3);
    let silent = TestEngine::start(move |_| vec![(stall, response("200 OK", "", b"{}"))]);
    let body = br#"{"data":[{"id":"Qwen3-8B-GGUF"}]}"#;
    let mut head = response("200 OK", "", body);
    head.truncate(head.len() - body.len() + 5);
    let stalled_body = TestEngine::start(move |_| {
        vec![(Duration::ZERO, head.clone()), (stall, b"never".to_vec())]
    });
    let lemonade = TestEngine::json(LEMONADE_MODELS);

    for (slow, within, limit) in [
        (&silent, far(), Duration::from_millis(1500)),
        (
            &silent,
            Duration::from_millis(150),
            Duration::from_millis(1000),
        ),
        (&stalled_body, far(), Duration::from_millis(1500)),
    ] {
        let env = engines_at(slow.port, lemonade.port);
        let started = Instant::now();
        let catalog = catalog_with(&env, within).unwrap();
        let took = started.elapsed();
        assert!(took < limit, "took {took:?}");
        if within == far() {
            assert!(took >= Duration::from_millis(400), "took {took:?}");
        }
        assert_eq!(ids(&catalog), ["lemonade:Qwen3-8B-GGUF"]);
    }

    let env = engines_at(silent.port, lemonade.port);
    let (catalog, report) = assembled(&env).unwrap();
    assert_eq!(ids(&catalog), ["lemonade:Qwen3-8B-GGUF"]);
    assert_eq!(catalog.models_source.source, CatalogSource::Live);
    assert_eq!(report.failed_engines, 1);
    assert_eq!(
        crate::catalog_common::report_summary_from(
            &report,
            crate::catalog_common::ReportSource::LiveProbe
        )
        .as_deref(),
        Some("1 engine without a usable answer")
    );
}

/// An engine that accepts the connection and never answers is not "not running": with the
/// other engine not running, the call is a `Transport` error (so the Hub serves its last good
/// answer, marked stale), not an empty list. It ends within the 500 ms request limit.
#[test]
fn a_stalled_engine_alone_is_a_transport_error() {
    let stall = Duration::from_secs(3);
    // Accepts, reads the request, and sends nothing until long after the limit.
    let stalled = || TestEngine::start(move |_| vec![(stall, response("200 OK", "", b"{}"))]);
    let (ollama, lemonade) = (stalled(), stalled());
    for (env, engine) in [
        (engines_at(ollama.port, closed_port()), "Ollama"),
        (engines_at(closed_port(), lemonade.port), "Lemonade"),
    ] {
        let started = Instant::now();
        let error = catalog_with(&env, far()).unwrap_err();
        let took = started.elapsed();
        assert!(took < Duration::from_millis(1500), "took {took:?}");
        assert!(
            matches!(error, VendorAdapterError::Transport { .. }),
            "{error:?}"
        );
        assert_eq!(
            reason(&error),
            format!("the {engine} engine did not answer in time")
        );

        let cx = CatalogContext::new(None, env.as_ref(), Instant::now() + far());
        let probe = probe(&cx).unwrap();
        assert_eq!((probe.down(), probe.silent()), (1, 1));
    }

    // Both stalled: one error that names both engines.
    let env = engines_at(ollama.port, lemonade.port);
    let error = catalog_with(&env, far()).unwrap_err();
    assert_eq!(
        reason(&error),
        "the Ollama engine did not answer in time; the Lemonade engine did not answer in time"
    );
}

/// An engine that closes the connection in the middle of its answer has failed too.
#[test]
fn a_connection_broken_mid_answer_is_a_transport_error() {
    let body = OLLAMA_TAGS.as_bytes();
    let mut head = response("200 OK", "", body);
    head.truncate(head.len() - body.len() + 10);
    // Writes part of the body and closes: the body is shorter than its `Content-Length`.
    let broken = TestEngine::start(move |_| vec![(Duration::ZERO, head.clone())]);
    let env = engines_at(broken.port, closed_port());
    let error = catalog_with(&env, far()).unwrap_err();
    assert!(
        matches!(error, VendorAdapterError::Transport { .. }),
        "{error:?}"
    );
    assert_eq!(
        reason(&error),
        "the Ollama engine broke the connection before a full answer"
    );
}

/// An engine that answers with no models still answered: the list is served (empty, `live`)
/// and the stalled engine is counted, not turned into an error.
#[test]
fn an_empty_answer_with_a_stalled_engine_is_an_empty_counted_list() {
    let stall = Duration::from_secs(3);
    let stalled = TestEngine::start(move |_| vec![(stall, response("200 OK", "", b"{}"))]);
    let empty = TestEngine::json(r#"{"object":"list","data":[]}"#);
    let env = engines_at(stalled.port, empty.port);
    let (catalog, report) = assembled(&env).unwrap();
    assert!(catalog.models.is_empty());
    assert_eq!(catalog.models_source.source, CatalogSource::Live);
    assert_eq!(report.failed_engines, 1);
}

/// The live-probe log summary of `report`, as the local catalog logs it.
fn live_summary(report: &ParseReport) -> Option<String> {
    crate::catalog_common::report_summary_from(report, ReportSource::LiveProbe)
}

/// An engine that answers with an error status, next to one that answers, is counted as one
/// engine without a usable answer.
#[test]
fn an_error_status_next_to_an_answer_is_counted() {
    let failing = TestEngine::start(|_| {
        vec![(
            Duration::ZERO,
            response("500 Internal Server Error", "", b"TOPSECRET"),
        )]
    });
    let lemonade = TestEngine::json(LEMONADE_MODELS);
    let env = engines_at(failing.port, lemonade.port);
    let (catalog, report) = assembled(&env).unwrap();
    assert_eq!(ids(&catalog), ["lemonade:Qwen3-8B-GGUF"]);
    assert_eq!(report.failed_engines, 1);
    assert_eq!(
        live_summary(&report).as_deref(),
        Some("1 engine without a usable answer")
    );
}

/// An unusable address setting, next to an engine that answers, is counted as one engine
/// without a usable answer.
#[test]
fn an_unusable_setting_next_to_an_answer_is_counted() {
    let ollama = TestEngine::json(OLLAMA_TAGS);
    let env = settings(vec![
        ("OLLAMA_HOST", format!("127.0.0.1:{}", ollama.port)),
        ("FL_LEMONADE_HOST", "127.0.0.1".to_owned()),
        ("FL_LEMONADE_PORT", "0".to_owned()),
    ]);
    let (catalog, report) = assembled(&env).unwrap();
    assert_eq!(ids(&catalog), ["ollama:llama3.2:latest", "ollama:qwen3:8b"]);
    assert_eq!(report.failed_engines, 1);
    assert_eq!(
        live_summary(&report).as_deref(),
        Some("1 engine without a usable answer")
    );
}

/// `catalog()` logs its report once per call, for the `local` vendor and as the live probe.
#[test]
fn the_catalog_logs_its_report_as_the_live_probe() {
    use crate::catalog_common::take_reports_logged;

    let ollama = TestEngine::json(OLLAMA_TAGS);
    let failing = TestEngine::start(|_| {
        vec![(
            Duration::ZERO,
            response("500 Internal Server Error", "", b""),
        )]
    });
    take_reports_logged();
    catalog_with(&engines_at(ollama.port, failing.port), far()).unwrap();
    catalog_with(&engines_at(ollama.port, closed_port()), far()).unwrap();
    assert_eq!(
        take_reports_logged(),
        [
            (
                "local".to_owned(),
                ReportSource::LiveProbe,
                Some("1 engine without a usable answer".to_owned())
            ),
            ("local".to_owned(), ReportSource::LiveProbe, None),
        ]
    );
}

/// A host name that does not resolve is a failure, not "not running": with the other engine
/// not running, the call is a `Transport` error (so the Hub keeps its last good list), not an
/// empty list. `.invalid` never resolves (RFC 6761); a lookup that does not finish in 500 ms is
/// a failure too.
#[test]
fn a_host_name_that_does_not_resolve_is_a_transport_error() {
    let env = settings(vec![
        ("OLLAMA_HOST", "no-such-engine.invalid:11434".to_owned()),
        ("FL_LEMONADE_HOST", "127.0.0.1".to_owned()),
        ("FL_LEMONADE_PORT", closed_port().to_string()),
    ]);
    let error = catalog_with(&env, far()).unwrap_err();
    assert!(
        matches!(error, VendorAdapterError::Transport { .. }),
        "{error:?}"
    );
    let reason = reason(&error);
    assert!(
        [
            "the Ollama engine host name does not resolve",
            "the Ollama engine did not answer in time"
        ]
        .contains(&reason),
        "{reason}"
    );
    assert!(!reason.contains("no-such-engine"), "{reason}");
}

#[test]
fn a_deadline_that_has_passed_is_a_transport_error() {
    let env = engines_at(closed_port(), closed_port());
    let cx = CatalogContext::new(None, env.as_ref(), Instant::now());
    let error = LocalCatalogAdapter.catalog(&cx).unwrap_err();
    assert!(
        matches!(error, VendorAdapterError::Transport { .. }),
        "{error:?}"
    );
}

/// More than 1 MiB is an error, with or without a `Content-Length`; exactly 1 MiB is read.
#[test]
fn an_answer_larger_than_1_mib_is_refused() {
    let limit = 1024 * 1024;
    let padded = |len: usize| {
        let mut body = OLLAMA_TAGS.as_bytes().to_vec();
        body.resize(len, b' ');
        body
    };
    let with_length = padded(limit + 1);
    let oversized =
        TestEngine::start(move |_| vec![(Duration::ZERO, response("200 OK", "", &with_length))]);
    let without_length = padded(limit + 1);
    let streamed = TestEngine::start(move |_| {
        let mut bytes = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        bytes.extend_from_slice(&without_length);
        vec![(Duration::ZERO, bytes)]
    });
    for engine in [&oversized, &streamed] {
        let env = engines_at(engine.port, closed_port());
        let error = catalog_with(&env, far()).unwrap_err();
        assert!(
            matches!(error, VendorAdapterError::Protocol { .. }),
            "{error:?}"
        );
        assert_eq!(
            reason(&error),
            "the Ollama engine answered with more than 1 MiB"
        );
    }

    let at_limit = padded(limit);
    let exact =
        TestEngine::start(move |_| vec![(Duration::ZERO, response("200 OK", "", &at_limit))]);
    let env = engines_at(exact.port, closed_port());
    assert_eq!(
        ids(&catalog_with(&env, far()).unwrap()),
        ["ollama:llama3.2:latest", "ollama:qwen3:8b"]
    );
}

/// A compressed answer is capped after decoding: a small gzip body that expands far past 1 MiB
/// is refused quickly, and decoding stops at the cap. The body ends with bytes that are not
/// gzip, which fail the read if the decoder reaches them: so `TooLarge` (not "unreachable")
/// shows that the rest of the body was never decoded or held.
#[test]
fn a_compressed_answer_is_capped_after_decoding() {
    use flate2::{Compression, write::GzEncoder};

    // A valid answer and 256 MiB of spaces, in gzip members of 1 MiB (a gzip body may hold
    // several members, one after another): about 256 KiB on the wire. Then a broken member.
    let gzip_member = |bytes: &[u8]| {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    };
    let spaces = gzip_member(&vec![b' '; 1024 * 1024]);
    let mut gzip = gzip_member(OLLAMA_TAGS.as_bytes());
    for _ in 0..256 {
        gzip.extend_from_slice(&spaces);
    }
    gzip.extend_from_slice(b"not gzip");
    assert!(gzip.len() < 1024 * 1024, "{}", gzip.len());
    let bomb = TestEngine::start(move |_| {
        vec![(
            Duration::ZERO,
            response("200 OK", "Content-Encoding: gzip\r\n", &gzip),
        )]
    });
    let env = engines_at(bomb.port, closed_port());
    let started = Instant::now();
    let error = catalog_with(&env, far()).unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        reason(&error),
        "the Ollama engine answered with more than 1 MiB"
    );

    // A small compressed answer is still read.
    let small = gzip_member(OLLAMA_TAGS.as_bytes());
    let compressing = TestEngine::start(move |_| {
        vec![(
            Duration::ZERO,
            response("200 OK", "Content-Encoding: gzip\r\n", &small),
        )]
    });
    let env = engines_at(compressing.port, closed_port());
    assert_eq!(
        ids(&catalog_with(&env, far()).unwrap()),
        ["ollama:llama3.2:latest", "ollama:qwen3:8b"]
    );
}

/// Each request asks for an uncompressed answer (`accept-encoding: identity`), from both
/// engines.
#[test]
fn requests_ask_for_an_uncompressed_answer() {
    let ollama = TestEngine::json(OLLAMA_TAGS);
    let lemonade = TestEngine::json(LEMONADE_MODELS);
    let env = engines_at(ollama.port, lemonade.port);
    catalog_with(&env, far()).unwrap();
    for engine in [&ollama, &lemonade] {
        let headers = engine.headers();
        assert_eq!(headers.len(), 1);
        let encodings: Vec<&String> = headers[0]
            .iter()
            .filter(|line| line.starts_with("accept-encoding:"))
            .collect();
        assert_eq!(encodings, ["accept-encoding: identity"]);
    }
}

/// A redirect is never followed, also to another loopback port: the request never leaves the
/// configured address.
#[test]
fn a_redirect_is_not_followed() {
    let target = TestEngine::json(OLLAMA_TAGS);
    let location = format!("Location: http://127.0.0.1:{}/api/tags\r\n", target.port);
    let redirecting =
        TestEngine::start(move |_| vec![(Duration::ZERO, response("302 Found", &location, b""))]);
    let env = engines_at(redirecting.port, closed_port());
    let error = catalog_with(&env, far()).unwrap_err();
    assert_eq!(
        reason(&error),
        "the Ollama engine answered with a redirect, which is not followed"
    );
    assert_eq!(redirecting.requests().len(), 1);
    assert!(target.requests().is_empty());
}

/// An unusable answer is a `Protocol` error with fixed text, never the answer's content; a
/// good answer from the other engine is still served.
#[test]
fn malformed_answers_are_errors_without_their_content() {
    for (body, problem) in [
        (
            r#"{"models":[{"name":"TOPSECRET-abc"#,
            "answered with invalid JSON",
        ),
        ("TOPSECRET-abc", "answered with invalid JSON"),
        (
            r#"{"TOPSECRET":[{"name":"x"}]}"#,
            "answered with a model list of the wrong shape",
        ),
        (
            r#"{"models":"TOPSECRET"}"#,
            "answered with a model list of the wrong shape",
        ),
    ] {
        let broken = TestEngine::json(body);
        let env = engines_at(broken.port, closed_port());
        let error = catalog_with(&env, far()).unwrap_err();
        assert_eq!(reason(&error), format!("the Ollama engine {problem}"));
        assert!(!error.to_string().contains("TOPSECRET"), "{error}");

        let lemonade = TestEngine::json(LEMONADE_MODELS);
        let env = engines_at(broken.port, lemonade.port);
        assert_eq!(
            ids(&catalog_with(&env, far()).unwrap()),
            ["lemonade:Qwen3-8B-GGUF"]
        );
    }

    let failing = TestEngine::start(|_| {
        vec![(
            Duration::ZERO,
            response("500 Internal Server Error", "", b"TOPSECRET"),
        )]
    });
    let env = engines_at(closed_port(), failing.port);
    let error = catalog_with(&env, far()).unwrap_err();
    assert_eq!(
        reason(&error),
        "the Lemonade engine answered with an HTTP error status"
    );
}

/// Ids with control characters, blank or too long ids, and ids the launch adapter would
/// replace with its default model are left out; the rest are served.
#[test]
fn unusable_and_unlaunchable_ids_are_skipped() {
    let long = "m".repeat(200);
    let ollama = TestEngine::json(&format!(
        r#"{{"models":[
            {{"name":"good:latest"}},
            {{"name":"evil\u001b[2J:latest"}},
            {{"name":"line\nbreak"}},
            {{"name":"   "}},
            {{"name":"{long}"}},
            {{"name":"-rm"}},
            {{"name":"has space"}}
        ]}}"#
    ));
    let lemonade = TestEngine::json(
        r#"{"data":[{"id":"Ok-Model"},{"id":"org/model"},{"id":"bell\u0007"},{"id":7}]}"#,
    );
    let env = engines_at(ollama.port, lemonade.port);
    let catalog = catalog_with(&env, far()).unwrap();
    catalog.validate().unwrap();
    assert_eq!(ids(&catalog), ["ollama:good:latest", "lemonade:Ok-Model"]);
}

/// An unusable address setting is an `InvalidConfig` error that names the setting, never its
/// value, when no engine answers; the other engine's models are served when it answers.
#[test]
fn an_unusable_address_setting_names_the_setting() {
    let lemonade = TestEngine::json(LEMONADE_MODELS);
    let bad = |lemonade_port: u16| {
        settings(vec![
            ("OLLAMA_HOST", "tcp://TOPSECRET:1".to_owned()),
            ("FL_LEMONADE_HOST", "127.0.0.1".to_owned()),
            ("FL_LEMONADE_PORT", lemonade_port.to_string()),
        ])
    };
    let error = catalog_with(&bad(closed_port()), far()).unwrap_err();
    assert!(
        matches!(error, VendorAdapterError::InvalidConfig { .. }),
        "{error:?}"
    );
    assert_eq!(
        reason(&error),
        "`OLLAMA_HOST` is not a usable Ollama address"
    );
    assert!(!error.to_string().contains("TOPSECRET"));
    assert_eq!(
        ids(&catalog_with(&bad(lemonade.port), far()).unwrap()),
        ["lemonade:Qwen3-8B-GGUF"]
    );

    let both = settings(vec![
        ("OLLAMA_HOST", "http://user@host".to_owned()),
        ("LEMONADE_PORT", "0".to_owned()),
    ]);
    assert_eq!(
        reason(&catalog_with(&both, far()).unwrap_err()),
        "`OLLAMA_HOST` is not a usable Ollama address; `LEMONADE_PORT` is not a usable \
         Lemonade address"
    );
}

#[test]
fn built_in_has_no_models_and_only_the_auto_posture() {
    let catalog = LocalCatalogAdapter.built_in();
    catalog.validate().unwrap();
    assert!(catalog.models.is_empty());
    assert_eq!(catalog.models_source, Provenance::built_in());
    assert_eq!(catalog.permission_source, Provenance::built_in());
    let postures: Vec<_> = catalog
        .permission_modes
        .iter()
        .map(|m| (m.posture.as_str(), m.is_default))
        .collect();
    assert_eq!(postures, [("auto", true)]);
    assert!(!LocalCatalogAdapter.reads_vendor_files());
    assert_eq!(LocalCatalogAdapter.vendor_id(), "local");
    let descriptor = LocalCatalogAdapter.descriptor();
    assert_eq!(descriptor.label, "Local models");
    assert_eq!(descriptor.colour, ColourToken::Slate);
}
