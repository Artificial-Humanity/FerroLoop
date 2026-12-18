use super::super::doc;
use super::*;
use fl_core::at::At;
use fl_core::ids::StateId;
use fl_core::state::{
    MergeMode, RuntimeEntry, SensitivityPatch, StatePayload, StateRevision, StateScope,
    UpsertStateArgs,
};
use fl_core::store::StateStore;

const METHOD: &str = "state_revisions_page";
const UNSUPPORTED: &str = "no such method `state_revisions_page`";

fn seed(store: &FerroStore, slug: &str) -> StateRevision {
    let entry = store
        .upsert_state(UpsertStateArgs {
            scope: StateScope::Workspace,
            slug: slug.into(),
            sensitivity: SensitivityPatch::Inherit,
            payload: StatePayload::Runtime(RuntimeEntry {
                value: json!(0),
                merge_mode: MergeMode::LastWriter,
            }),
            at: At::from_unix_millis(1),
            by: "test".into(),
        })
        .unwrap();
    store.state_revisions(&entry.id).unwrap().pop().unwrap()
}

fn put_row(store: &FerroStore, key: u64, row: &Value) {
    store
        .put_doc(doc::STATE_REVISIONS, &key.to_string(), row)
        .unwrap();
}

#[test]
fn sparse_keys_page_in_physical_order_and_keep_the_session_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("store.sock");
    let store = FerroStore::in_memory();
    let primary = seed(&store, "primary");
    let other = seed(&store, "other");
    let alias = StateId(crate::mint().unwrap());
    store
        .put_doc(doc::IDS, alias.as_str(), &json!("alias"))
        .unwrap();
    store
        .put_doc(doc::ALIASES, alias.as_str(), &json!(primary.entry_id))
        .unwrap();
    let mut historical = primary.clone();
    historical.entry_id = alias.clone();
    put_row(&store, 3, &json!(historical));
    for index in 1..=520 {
        let mut revision = if index % 3 == 0 { &other } else { &primary }.clone();
        revision.at = At::from_unix_millis(index);
        put_row(&store, index * 101, &json!(revision));
    }
    put_row(&store, u64::MAX, &json!(primary));
    put_row(&store, 0, &json!(other));
    store
        .put_doc(doc::META, doc::NEXT_STATE_REV, &json!(1))
        .unwrap();
    let expected = store.state_revisions_after(0).unwrap();
    assert_eq!(expected.len(), 524);
    assert_eq!(expected.last().unwrap().0, u64::MAX);
    let expected_history = store.state_revisions(&alias).unwrap();

    let server = FerroStoreServer::bind_unix(&socket, store).unwrap();
    let client = FerroStore::connect_uri(&format!("unix://{}", socket.display())).unwrap();
    for cutoff in [0, 101, 102, u64::MAX - 1, u64::MAX] {
        let suffix = expected.partition_point(|(seq, _)| *seq <= cutoff);
        assert_eq!(
            client.state_revisions_after(cutoff).unwrap(),
            expected[suffix..]
        );
    }
    assert_eq!(client.state_revisions(&alias).unwrap(), expected_history);
    assert_eq!(
        client.state_revisions(&primary.entry_id).unwrap(),
        expected_history
    );

    // Resolve the old alias through the actual server, then retarget it
    // just before the first page request. The API must use the lookup's pin.
    let live = server.store();
    let history = with_peer(
        dir.path(),
        |wire| {
            let upstream = connect_unix(socket.to_str().unwrap()).unwrap();
            let mut session = Value::Null;
            loop {
                let Incoming::Value(request) = wire.read_value(MAX_FRAME_BYTES as usize).unwrap()
                else {
                    panic!("expected request on the pinned connection");
                };
                let method = request["method"].as_str().unwrap();
                assert!(matches!(method, "txn_read" | METHOD | "close_session"));
                let params = request["params"].clone();
                if !session.is_null() {
                    assert_eq!(params["session"], session);
                }
                if method == METHOD && params["after"].is_null() {
                    live.put_doc(doc::ALIASES, alias.as_str(), &json!(other.entry_id))
                        .unwrap();
                }
                let result = upstream.call(method, params).unwrap();
                if session.is_null() {
                    session = result["session"].clone();
                    assert!(session.is_u64());
                }
                if method == "close_session" {
                    break;
                }
                reply(wire, &request, result);
            }
        },
        |client| client.state_revisions(&alias),
    )
    .unwrap();
    assert_eq!(history, expected_history);
    live.put_doc(doc::ALIASES, alias.as_str(), &json!(primary.entry_id))
        .unwrap();

    let raw = connect_unix(socket.to_str().unwrap()).unwrap();
    let session = raw.call("open_session", json!({})).unwrap()["session"].clone();
    assert!(raw.call(METHOD, json!({})).is_err());
    let foreign = connect_unix(socket.to_str().unwrap()).unwrap();
    assert!(foreign.call(METHOD, json!({"session": session})).is_err());
    let first = raw.call(METHOD, json!({"session": session})).unwrap();
    assert_eq!(first["rows"].as_array().unwrap().len(), 256);
    assert_eq!(first["more"], true);
    assert_eq!(first["rows"][0][0], "0");

    // "9" is past the first page. A replacement for a late key also stays invisible.
    put_row(live, 9, &json!(other));
    put_row(live, u64::MAX, &json!(other));
    live.put_doc(doc::META, doc::NEXT_STATE_REV, &json!(u64::MAX))
        .unwrap();
    let mut page = first;
    let mut physical = Vec::<(String, StateRevision)>::new();
    loop {
        let more = page["more"].as_bool().unwrap();
        let rows: Vec<_> = serde_json::from_value(page["rows"].take()).unwrap();
        assert!(rows.len() <= 256);
        physical.extend(rows);
        if !more {
            break;
        }
        let after = &physical.last().unwrap().0;
        page = raw
            .call(METHOD, json!({"session": session, "after": after}))
            .unwrap();
    }
    assert!(physical.windows(2).all(|pair| pair[0].0 < pair[1].0));
    let mut pinned: Vec<_> = physical
        .into_iter()
        .skip(1)
        .map(|(id, revision)| (id.parse::<u64>().unwrap(), revision))
        .collect();
    pinned.sort_by_key(|(seq, _)| *seq);
    assert_eq!(pinned, expected);
    let latest = client.state_revisions_after(0).unwrap();
    assert_eq!(latest.len(), expected.len() + 1);
    assert_eq!(latest.last().unwrap().1, other);
}

fn request(stream: &mut UnixStream, method: &str, params: Value) -> (Value, usize) {
    write_frame(
        stream,
        &json!({"id": u64::MAX, "method": method, "params": params}),
    )
    .unwrap();
    read_frame(stream, MAX_FRAME_BYTES as usize).unwrap()
}

#[test]
fn frame_budget_counts_escaped_bytes_and_returns_an_error_for_a_single_oversized_row() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("store.sock");
    let store = FerroStore::in_memory();
    let mut revision = json!(seed(&store, "large"));
    // A NUL takes six bytes in JSON. Set the row's exact size using a
    // full envelope with the largest frame id and a continuation.
    let mut payload = "\0".repeat(2_000_000);
    revision["by"] = json!(payload);
    let sample = json!({
        "id": u64::MAX, "ok": true, "result": {"rows": [["1", revision]], "more": true}
    });
    let fill = MAX_FRAME_BYTES as usize - 1 - serde_json::to_vec(&sample).unwrap().len();
    payload.push_str(&"x".repeat(fill));
    revision["by"] = json!(payload);
    put_row(&store, 1, &revision);
    put_row(&store, 2, &revision);
    let server = FerroStoreServer::bind_unix(&socket, store).unwrap();
    let mut stream = UnixStream::connect(&socket).unwrap();
    stream.set_read_timeout(Some(CALL_TIMEOUT)).unwrap();
    assert_eq!(read_frame(&mut stream, 1024).unwrap().0["auth"], "ok");
    let session = request(&mut stream, "open_session", json!({})).0["result"]["session"].clone();
    let (first, bytes) = request(&mut stream, METHOD, json!({"session": session}));
    assert_eq!(first["ok"], true);
    assert_eq!(first["result"]["rows"].as_array().unwrap().len(), 1);
    assert_eq!(first["result"]["more"], true);
    assert_eq!(bytes - 4, MAX_FRAME_BYTES as usize - 1);

    let client = FerroStore::connect_uri(&format!("unix://{}", socket.display())).unwrap();
    // The normal client has a shorter frame id and can read both rows separately.
    let rows = client.state_revisions_after(0).unwrap();
    assert_eq!(rows.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(), [1, 2]);
    assert!(rows.iter().all(|(_, row)| row.by == payload));

    // Exercise the old scan on the actual server, then relay its overflow
    // through an old-server fixture missing the paging method.
    let legacy = request(
        &mut stream,
        "txn_read",
        json!({"session": session, "read": {"p": "scan", "collection": "state_revisions"}}),
    )
    .0;
    assert_eq!(legacy["ok"], false);
    let scan_error = legacy["error"].as_str().unwrap();
    assert!(
        scan_error.contains("more than one 16 MiB frame holds"),
        "{scan_error}"
    );
    let result = with_peer(
        dir.path(),
        |wire| {
            open_pin(wire);
            let page = next_request(wire, METHOD);
            reject(wire, &page, UNSUPPORTED);
            let scan = next_request(wire, "txn_read");
            reject(wire, &scan, scan_error);
            next_request(wire, "close_session");
        },
        |client| client.state_revisions_after(0),
    );
    let error = result.unwrap_err();
    assert!(
        error.to_string().contains("upgrade the FerroStore server"),
        "{error}"
    );

    payload.push_str(&"x".repeat(64));
    revision["by"] = json!(payload);
    put_row(server.store(), 1, &revision);
    let result = client.state_revisions_after(0);
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("16 MiB frame budget")
    );
}

fn with_peer<T>(
    dir: &Path,
    script: impl FnOnce(&mut UnixIo) + Send,
    read: impl FnOnce(&FerroStore) -> T,
) -> T {
    let socket = dir.join("peer.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let result = thread::scope(|scope| {
        let worker = scope.spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(CALL_TIMEOUT)).unwrap();
            let mut wire = UnixIo::new(stream, FrameCounter::default());
            wire.write_value(&json!({"auth":"ok","scope":"read"}))
                .unwrap();
            script(&mut wire);
        });
        let client = FerroStore::connect_uri(&format!("unix://{}", socket.display())).unwrap();
        let result = read(&client);
        worker.join().unwrap();
        result
    });
    fs::remove_file(socket).unwrap();
    result
}

fn next_request(wire: &mut UnixIo, method: &str) -> Value {
    let Incoming::Value(request) = wire.read_value(MAX_FRAME_BYTES as usize).unwrap() else {
        panic!("expected request {method}");
    };
    assert_eq!(request["method"], method);
    request
}

fn reply(wire: &mut UnixIo, request: &Value, result: Value) {
    wire.write_value(&json!({"id":request["id"], "ok":true, "result":result}))
        .unwrap();
}

fn reject(wire: &mut UnixIo, request: &Value, error: &str) {
    wire.write_value(&json!({"id":request["id"], "ok":false, "error":error}))
        .unwrap();
}

fn open_pin(wire: &mut UnixIo) {
    let request = next_request(wire, "open_session");
    reply(wire, &request, json!({"session":12,"base_seq":34}));
}

#[test]
fn legacy_fallback_requires_exact_unsupported_and_keeps_the_pin() {
    let dir = tempfile::tempdir().unwrap();
    let row = seed(&FerroStore::in_memory(), "legacy");
    for error in [UNSUPPORTED.to_owned(), backend(UNSUPPORTED).to_string()] {
        let rows = with_peer(
            dir.path(),
            |wire| {
                open_pin(wire);
                let page = next_request(wire, METHOD);
                assert_eq!(page["params"], json!({"session":12, "after":null}));
                reject(wire, &page, &error);
                let scan = next_request(wire, "txn_read");
                assert_eq!(
                    scan["params"],
                    json!({
                        "session":12, "read":{"p":"scan","collection":"state_revisions"}
                    })
                );
                reply(
                    wire,
                    &scan,
                    json!({
                        "result":[["10", row],["2", row],["5", row]], "hash":"a".repeat(64)
                    }),
                );
                assert_eq!(next_request(wire, "close_session")["params"]["session"], 12);
            },
            |client| client.state_revisions_after(2),
        )
        .unwrap();
        assert_eq!(rows, [(5, row.clone()), (10, row.clone())]);
    }

    let unrelated = format!("request rejected: {UNSUPPORTED}");
    let error = with_peer(
        dir.path(),
        |wire| {
            open_pin(wire);
            let page = next_request(wire, METHOD);
            reject(wire, &page, &unrelated);
            next_request(wire, "close_session");
        },
        |client| client.state_revisions_after(0),
    )
    .unwrap_err();
    assert!(matches!(error, StoreError::Backend(detail) if detail == unrelated));
}

#[test]
fn a_page_failure_never_returns_partial_history_or_retries_with_a_scan() {
    let dir = tempfile::tempdir().unwrap();
    let row = seed(&FerroStore::in_memory(), "interrupted");
    for failure in ["disconnect", "unsupported", "empty page"] {
        let error = with_peer(
            dir.path(),
            |wire| {
                open_pin(wire);
                let first = next_request(wire, METHOD);
                reply(wire, &first, json!({"rows":[["1", row]], "more":true}));
                let second = next_request(wire, METHOD);
                assert_eq!(second["params"], json!({"session":12, "after":"1"}));
                match failure {
                    "disconnect" => return,
                    "unsupported" => reject(wire, &second, UNSUPPORTED),
                    _ => reply(wire, &second, json!({"rows":[], "more":false})),
                }
                next_request(wire, "close_session");
            },
            |client| client.state_revisions_after(0),
        )
        .unwrap_err();
        let expected = match failure {
            "disconnect" => "connection closed",
            "unsupported" => UNSUPPORTED,
            _ => "reply has invalid row count",
        };
        assert!(error.to_string().contains(expected), "{error}");
    }
}
