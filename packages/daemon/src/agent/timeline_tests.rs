use super::*;
fn options() -> Value {
    json!({"timestamp":"2026-10-01T00:00:00.000Z","turnId":"turn"})
}
fn tool(status: &str) -> Value {
    json!({"type":"tool_call","callId":"call","name":"read","status":status,"detail":{"type":"read","filePath":"file"},"opaque":{"keep":true}})
}
fn interleaved() -> Timeline {
    let mut timeline = Timeline::seed(&json!({"epoch":"epoch"})).unwrap();
    timeline.append(tool("running"), &options());
    timeline.append(json!({"type":"user_message","text":"middle"}), &options());
    timeline.append(tool("completed"), &options());
    timeline
}

#[test]
fn tool_text_truncation_preserves_utf16_boundaries() {
    for (text, limit, expected) in [
        ("abcd", 4, "abcd"),
        ("ééé", 3, "ééé"),
        ("😀😀", 4, "😀😀"),
        ("abc😀 x", 5, "abc…"),
        ("abcdef", 4, "abc…"),
    ] {
        let mut item = json!({"output":text});
        truncate_field(&mut item, "output", limit, "…");
        assert_eq!(item["output"], expected);
    }
}

#[test]
fn noncontiguous_tool_ranges_do_not_skip_after_pages() {
    let timeline = interleaved();
    let first =
        timeline.fetch(&json!({"direction":"after","cursor":{"epoch":"epoch","seq":0},"limit":1}));
    assert_eq!(first["rows"].as_array().unwrap().len(), 1);
    assert_eq!(
        first["rows"][0]["sourceSeqRanges"],
        json!([{"startSeq":1,"endSeq":1},{"startSeq":3,"endSeq":3}])
    );
    assert_eq!(first["endSeq"], 1);
    assert_eq!(first["hasNewer"], true);
    let second =
        timeline.fetch(&json!({"direction":"after","cursor":{"epoch":"epoch","seq":1},"limit":1}));
    assert_eq!(second["rows"][0]["item"]["type"], "user_message");
    assert_eq!(second["endSeq"], 2);
    let third =
        timeline.fetch(&json!({"direction":"after","cursor":{"epoch":"epoch","seq":2},"limit":1}));
    assert_eq!(third["rows"][0]["item"]["status"], "completed");
    assert_eq!(third["endSeq"], 3);
}
#[test]
fn tail_expands_interleaved_updates_but_before_uses_display_anchors() {
    let timeline = interleaved();
    let tail = timeline.fetch(&json!({"limit":1}));
    assert_eq!(tail["rows"].as_array().unwrap().len(), 2);
    assert_eq!(tail["startSeq"], 1);
    assert_eq!(tail["endSeq"], 3);
    let older =
        timeline.fetch(&json!({"direction":"before","cursor":{"epoch":"epoch","seq":3},"limit":1}));
    assert_eq!(older["rows"][0]["seqStart"], 2);
    assert_eq!(older["hasOlder"], true);
    let oldest =
        timeline.fetch(&json!({"direction":"before","cursor":{"epoch":"epoch","seq":2},"limit":1}));
    assert_eq!(oldest["rows"][0]["seqStart"], 1);
    assert_eq!(oldest["rows"][0]["seqEnd"], 3);
    assert_eq!(oldest["hasOlder"], false);
}
#[test]
fn epoch_and_retention_gaps_reset_to_tail() {
    let timeline = Timeline::seed(
        &json!({"epoch":"current","nextSeq":7,"items":[{"type":"user_message","text":"retained"}]}),
    )
    .unwrap();
    let stale = timeline.fetch(&json!({"direction":"before","cursor":{"epoch":"old","seq":20}}));
    assert_eq!(stale["reset"], true);
    assert_eq!(stale["staleCursor"], true);
    assert_eq!(stale["direction"], "before");
    let gap = timeline.fetch(&json!({"direction":"after","cursor":{"epoch":"current","seq":2}}));
    assert_eq!(gap["gap"], true);
    assert_eq!(gap["reset"], true);
    assert_eq!(gap["startSeq"], 7);
    let adjacent =
        timeline.fetch(&json!({"direction":"after","cursor":{"epoch":"current","seq":6}}));
    assert_eq!(adjacent["gap"], false);
    assert_eq!(adjacent["endSeq"], 7);
}
#[test]
fn text_merges_respect_turn_and_message_identity() {
    let mut timeline = Timeline::new();
    timeline.append(
        json!({"type":"assistant_message","text":"a","messageId":"m"}),
        &options(),
    );
    timeline.append(json!({"type":"assistant_message","text":"b"}), &options());
    timeline.append(
        json!({"type":"assistant_message","text":"c","messageId":"other"}),
        &options(),
    );
    timeline.append(
        json!({"type":"assistant_message","text":"d","messageId":"other"}),
        &json!({"turnId":"second"}),
    );
    assert_eq!(
        timeline
            .items()
            .iter()
            .map(|v| v["text"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["ab", "c", "d"]
    );
    assert_eq!(timeline.rows()[0]["collapsed"], json!(["assistant_merge"]));
}
#[test]
fn tool_merge_keeps_known_details_opaque_metadata_and_terminal_error_rules() {
    let mut existing = tool("failed");
    existing["error"] = json!({"content":"failed"});
    existing["metadata"] = json!({"a":1,"clear":true});
    let incoming = json!({"type":"tool_call","callId":"call","status":"completed","detail":{"type":"unknown","input":null},"metadata":{"b":2,"clear":null}});
    merge_tool_items(&mut existing, incoming);
    assert_eq!(existing["detail"]["type"], "read");
    assert_eq!(existing["error"], Value::Null);
    assert_eq!(existing["metadata"], json!({"a":1,"clear":null,"b":2}));
    assert_eq!(existing["opaque"], json!({"keep":true}));
    merge_tool_items(&mut existing, json!({"status":"failed","metadata":null}));
    assert!(existing.get("error").is_none());
    assert_eq!(existing["metadata"]["b"], 2);
}
#[test]
fn replay_keeps_plugin_anchor_and_uses_only_the_newest_snapshot() {
    let update = |seq, title| {
        json!({"seq":seq,"item":{
            "type":"plugin","pluginId":"editor","id":"tab","title":title
        }})
    };
    let mut initial = update(1, "old");
    initial["item"]["obsolete"] = json!(true);
    let rows = project_rows(
        [
            initial,
            json!({"seq":2,"item":{"type":"user_message","text":"between"}}),
            update(3, "updated"),
            update(4, "latest"),
        ]
        .into_iter(),
    );
    assert_eq!(rows[0]["seqStart"], 1);
    assert_eq!(rows[0]["seqEnd"], 4);
    assert_eq!(rows[0]["item"]["title"], "latest");
    assert!(rows[0]["item"].get("obsolete").is_none());
    assert_eq!(
        rows[0]["sourceSeqRanges"],
        json!([
            {"startSeq":1,"endSeq":1},{"startSeq":3,"endSeq":4}
        ])
    );
    assert_eq!(rows[0]["collapsed"], json!(["identity"]));
    assert_eq!(rows[1]["item"]["text"], "between");
}
#[test]
fn tool_identity_does_not_merge_across_turns() {
    let mut timeline = Timeline::new();
    timeline.append(tool("running"), &options());
    timeline.append(tool("completed"), &json!({"turnId":"next"}));
    assert_eq!(timeline.items().len(), 2);
}
#[test]
fn a_call_id_reused_by_the_next_turn_keeps_each_lifecycle() {
    let turn = |id: &str| json!({"timestamp":"2026-10-01T00:00:00.000Z","turnId":id});
    let lifecycles = |rows: Vec<Value>| {
        rows.iter()
            .filter(|row| row["item"]["type"] == "tool_call")
            .map(|row| {
                (
                    row["turnId"].as_str().unwrap().to_owned(),
                    row["item"]["status"].as_str().unwrap().to_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    let completed = vec![
        ("first".to_owned(), "completed".to_owned()),
        ("second".to_owned(), "completed".to_owned()),
    ];
    // A background call of the first turn completes after the next turn
    // started a call with the same ID.
    let mut timeline = Timeline::new();
    for (status, id) in [
        ("running", "first"),
        ("running", "second"),
        ("completed", "first"),
        ("completed", "second"),
    ] {
        timeline.append(tool(status), &turn(id));
    }
    assert_eq!(lifecycles(timeline.rows()), completed);

    // The same when both calls were evicted from the resident tail.
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    timeline.append(tool("running"), &turn("first"));
    timeline.append(tool("running"), &turn("second"));
    for _ in 0..RESIDENT_ROWS {
        timeline.append(
            json!({"type":"user_message","text":"later"}),
            &turn("later"),
        );
    }
    timeline.persist(&path, "agent").unwrap();
    let mut timeline = Timeline::load(&path, "agent").unwrap();
    assert!(timeline.base > 1, "both calls are stored only");
    for id in ["first", "second"] {
        timeline
            .append_persisted(&path, "agent", tool("completed"), &turn(id))
            .unwrap();
    }
    let saved = Timeline::load(&path, "agent").unwrap();
    assert_eq!(lifecycles(saved.all_rows().unwrap()), completed);
}
#[test]
fn checkpoint_recovery_retains_cursor_ranges_and_user_enrichment() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("timeline.sqlite3");
    let mut timeline = interleaved();
    timeline.append_persisted(&path,"agent",json!({"type":"user_message","text":"accepted","clientMessageId":"client","opaque":null}),&options()).unwrap();
    let recovered = Timeline::load(&path, "agent").unwrap();
    assert_eq!(
        recovered.fetch(&json!({"limit":0})),
        timeline.fetch(&json!({"limit":0}))
    );
    assert_eq!(
        recovered.submitted_user_message("client").unwrap().unwrap()["item"]["opaque"],
        Value::Null
    );
    let mut recovered = recovered;
    let enriched = recovered
        .enrich_submitted_user_message("client", "provider-id")
        .unwrap();
    assert_eq!(enriched["providerMessageId"], "provider-id");
    assert!(Timeline::load(&path, "wrong").is_err());
}
#[test]
fn corrupt_checkpoint_is_not_silently_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("timeline.sqlite3");
    std::fs::write(&path, "{broken").unwrap();
    assert!(Timeline::load(&path, "agent").is_err());
    assert!(
        Timeline::load(&dir.path().join("missing"), "agent")
            .unwrap()
            .items()
            .is_empty()
    );
}

#[test]
fn obsolete_checkpoint_is_recreated_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("timeline.sqlite3");
    let database = rusqlite::Connection::open(&path).unwrap();
    database
        .execute_batch(
            "CREATE TABLE timeline_metadata (
            id INTEGER PRIMARY KEY, version INTEGER, agent_id TEXT,
            epoch TEXT, next_seq INTEGER, min_seq INTEGER
         );
         INSERT INTO timeline_metadata VALUES (1, 1, 'agent', 'old-epoch', 2, 0);
         CREATE TABLE timeline_rows (position INTEGER PRIMARY KEY, row_json TEXT);",
        )
        .unwrap();
    database
        .execute(
            "INSERT INTO timeline_rows VALUES (0, ?1)",
            [interleaved().rows[0].to_string()],
        )
        .unwrap();
    drop(database);
    let before = std::fs::read(&path).unwrap();
    assert!(!Timeline::checkpoint_exists(&path, "agent").unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let loaded = Timeline::load(&path, "agent").unwrap();
    assert!(loaded.items().is_empty());
    assert_eq!(loaded.next_seq(), 1);
    assert_ne!(loaded.epoch(), "old-epoch");
    assert!(Timeline::checkpoint_exists(&path, "agent").unwrap());
    drop(loaded);
    assert!(Timeline::load(&path, "agent").unwrap().items().is_empty());
}

#[test]
fn failed_checkpoint_does_not_publish_mutated_projection() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("file");
    std::fs::write(&blocker, "not a directory").unwrap();
    let mut timeline = interleaved();
    let before = timeline.fetch(&json!({"limit":0}));
    assert!(
        timeline
            .append_persisted(&blocker.join("child"), "agent", tool("failed"), &options())
            .is_err()
    );
    assert_eq!(timeline.fetch(&json!({"limit":0})), before);
}
#[test]
fn coalescer_leading_trailing_and_terminal_flush() {
    let mut coalescer = StreamCoalescer::default();
    let event = |text| json!({"type":"timeline","provider":"codex","turnId":"turn","item":{"type":"assistant_message","text":text,"messageId":"m"}});
    assert_eq!(coalescer.handle("a", &event("first"), 0).unwrap().len(), 1);
    assert!(coalescer.handle("a", &event("a"), 1).unwrap().is_empty());
    assert!(coalescer.handle("a", &event("b"), 2).unwrap().is_empty());
    assert_eq!(coalescer.next_deadline(), Some(61));
    assert!(coalescer.flush_due(60).is_empty());
    assert_eq!(coalescer.flush_due(61)[0]["item"]["text"], "ab");
    assert!(
        coalescer
            .handle(
                "a",
                &json!({"type":"timeline","provider":"codex","item":tool("running")}),
                62
            )
            .unwrap()
            .is_empty()
    );
    let out = coalescer
        .handle(
            "a",
            &json!({"type":"timeline","provider":"codex","item":tool("completed")}),
            63,
        )
        .unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["item"]["status"], "completed");
    assert!(coalescer.next_deadline().is_none());
}
#[test]
fn subagent_upserts_preserve_omitted_and_clear_explicit_null() {
    let mut store = SubagentStore::default();
    store.apply("a","codex",&json!({"type":"upsert","id":"child","title":"Title","status":"completed","timestamp":"2026-01-01"})).unwrap();
    store
        .apply(
            "a",
            "codex",
            &json!({"type":"upsert","id":"child","subtitle":"New","timestamp":"2026-01-02"}),
        )
        .unwrap();
    assert_eq!(store.get("a", "child").unwrap()["title"], "Title");
    assert_eq!(store.get("a", "child").unwrap()["status"], "completed");
    store
        .apply(
            "a",
            "codex",
            &json!({"type":"upsert","id":"child","title":null}),
        )
        .unwrap();
    assert_eq!(store.get("a", "child").unwrap()["title"], Value::Null);
    store.apply("a","codex",&json!({"type":"timeline","id":"child","item":{"type":"assistant_message","text":"hello"}})).unwrap();
    assert_eq!(
        store.fetch_timeline("a", "child", &json!({})).unwrap()["rows"][0]["item"]["text"],
        "hello"
    );
    assert_eq!(store.delete_parent("a").len(), 1);
    assert!(store.fetch_timeline("a", "child", &json!({})).is_err());
}
#[test]
fn curation_presents_tools_messages_and_tasks() {
    let items = vec![
        json!({"type":"assistant_message","text":" hi "}),
        json!({"type":"reasoning","text":" think "}),
        json!({"type":"tool_call","callId":"t","name":"read","detail":{"type":"read","filePath":"src/main.rs"}}),
        json!({"type":"todo","items":[{"text":"work","completed":true}]}),
        json!({"type":"tool_call","callId":"m","agentMessage":{"event":"finished","sender":{"id":"peer","title":"Peer"},"text":" done "}}),
    ];
    let entries = crate::activity::curate(&items, &json!({"labelAssistantMessages":true})).unwrap();
    assert_eq!(entries,json!([{"text":"[Assistant] hi"},{"text":"[Thought] think"},{"text":"[Read] src/main.rs"},{"text":"[Tasks]"},{"text":"- [x] work"},{"text":"[Agent finished] Peer"},{"text":"done"}]).as_array().unwrap().clone());
}
#[test]
fn fork_budget_and_checkpoint_crossing_are_enforced() {
    let timeline = interleaved();
    let bad = crate::activity::build_fork_context(
        &json!({"rows":timeline.rows(),"cursorBoundary":{"timelineEpoch":"epoch","cursor":{"epoch":"epoch","seq":2}}}),
    );
    assert!(bad.unwrap_err().to_string().contains("checkpoint changed"));
    let huge = "😀".repeat(60_000);
    let row = json!({"seq":1,"timestamp":"now","item":{"type":"assistant_message","text":huge}});
    let fork =
        crate::activity::build_fork_context(&json!({"rows":[row],"agentTitle":" Title "})).unwrap();
    let text = fork["attachment"]["text"].as_str().unwrap();
    assert!(text.encode_utf16().count() <= 100_000);
    assert!(text.contains("[Message truncated]"));
    assert!(text.contains("Source agent: Title"));
    assert_eq!(fork["itemCount"], 1);
}
#[test]
fn fork_validates_nonresident_tool_ranges_before_selecting_a_bounded_suffix() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("timeline.sqlite3");
    let mut timeline = interleaved();
    let opts = options();
    let text = "A".repeat(1024);
    for n in 0..RESIDENT_ROWS * 2 {
        timeline.append(
            json!({"type":"user_message","text":format!("{n}: {text}")}),
            &opts,
        );
    }
    timeline.persist(&path, "agent")?;
    let saved = Timeline::open_saved(&path, "agent")?;
    let live = Timeline::load(&path, "agent")?;
    let fork = |timeline: &Timeline, seq| {
        crate::activity::build_projected_fork_context(
            &json!({"cursorBoundary":{"timelineEpoch":"epoch","cursor":{"epoch":"epoch","seq":seq}}}),
            timeline,
        )
    };
    for source in [&saved, &live] {
        storage::take_read_counts();
        assert!(
            fork(source, 2)
                .unwrap_err()
                .to_string()
                .contains("checkpoint changed")
        );
        assert!(
            fork(source, 1)
                .unwrap_err()
                .to_string()
                .contains("no longer available")
        );
        assert_eq!(storage::take_read_counts().0, 0);
        for seq in [4, RESIDENT_ROWS + 16, RESIDENT_ROWS * 2 + 3] {
            let actual = fork(source, seq)?;
            let decoded = storage::take_read_counts().0;
            assert_eq!(actual, fork(&timeline, seq)?);
            assert_eq!(actual["itemCount"], seq - 1);
            assert!(decoded <= (seq - 1).min(98), "read {decoded} rows at {seq}");
            let body = actual["attachment"]["text"].as_str().unwrap();
            assert!(body.contains(&format!("[User] {}: A", seq - 4)));
            assert!(!body.contains(&format!("[User] {}: A", seq - 3)));
        }
    }
    Ok(())
}

#[test]
#[ignore = "compare saved fork against materializing every projected row"]
fn perf_saved_fork() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    let opts = options();
    let body = "a".repeat(1024);
    for _ in 0..512 {
        timeline.append(json!({"type":"user_message","text":body}), &opts);
    }
    timeline.persist(&path, "agent")?;
    let saved = Timeline::open_saved(&path, "agent")?;
    let expected = crate::activity::build_projected_fork_context(&Value::Null, &timeline)?;
    for trial in 0..4 {
        for materialize in [trial % 2 == 0, trial % 2 != 0] {
            storage::take_read_counts();
            let start = std::time::Instant::now();
            let loaded;
            let source = if materialize {
                loaded = Timeline {
                    rows: saved.all_rows()?,
                    ..Timeline::new()
                };
                &loaded
            } else {
                &saved
            };
            let result = crate::activity::build_projected_fork_context(&Value::Null, source)?;
            let elapsed = start.elapsed();
            let (decoded, _) = storage::take_read_counts();
            assert_eq!(result, expected);
            eprintln!("saved fork materialize={materialize}: {elapsed:?}, decoded {decoded}");
        }
    }
    Ok(())
}

#[test]
fn prompt_previews_collapse_whitespace_and_respect_utf16_boundaries() {
    let prefix = "가".repeat(118);
    let exact = format!("{prefix}𐐀");
    let timeline = Timeline::seed(&json!({"items":[
        {"type":"user_message","text":" \t하나\n \u{2003}둘 \r\n"},
        {"type":"user_message","text":format!("{exact}\t ")},
        {"type":"user_message","text":format!("{exact}x")},
        {"type":"user_message","text":"\n\t "},
        {"type":"user_message","text":format!("{prefix}  long {}", "tail ".repeat(1000))}
    ]}))
    .unwrap();
    let result = timeline.prompts().unwrap();
    let previews = result["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["preview"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        previews,
        [
            "하나 둘",
            &exact,
            &format!("{prefix}…"),
            "",
            &format!("{prefix} …")
        ]
    );
}

#[test]
fn search_counts_rendered_blocks_and_preserves_literal_user_text() {
    let timeline=Timeline::seed(&json!({"items":[{"type":"assistant_message","text":"hello &amp; **world**\nnext line\n\n- target one\n- target two"},{"type":"user_message","text":"hello **world**"}]})).unwrap();
    assert_eq!(
        timeline.search(&json!({"query":"hello & world"})).unwrap()["locations"],
        json!([{"seq":1,"role":"assistant","count":1}])
    );
    assert!(
        timeline.search(&json!({"query":"one target"})).unwrap()["locations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        timeline.search(&json!({"query":"target"})).unwrap()["locations"][0]["count"],
        2
    );
}

#[test]
fn curated_activity_preserves_messages_and_controls_external_input() {
    let items = vec![
        json!({"type":"assistant_message","text":"a"}),
        json!({"type":"assistant_message","text":"b"}),
        json!({"type":"tool_call","callId":"external","name":"mcp__psess__send_agent_prompt","status":"completed","detail":{"type":"unknown","input":{"prompt":"Hello peer","agentId":"peer"}}}),
    ];
    let full = crate::activity::curate(&items, &json!({})).unwrap();
    assert_eq!(full[0]["text"], "ab");
    let text = full[1]["text"].as_str().unwrap();
    let input: Value = serde_json::from_str(&text[text.find('{').unwrap()..]).unwrap();
    assert_eq!(input, items[2]["detail"]["input"]);
    let concise =
        crate::activity::curate(&items, &json!({"includeExternalToolInput":false})).unwrap();
    let concise_text = concise[1]["text"].as_str().unwrap();
    assert!(concise_text.contains("Hello peer"));
    assert!(!concise_text.contains("agentId"));
}

#[test]
fn plugin_replacement_retains_anchor_and_opaque_data() {
    let mut timeline = Timeline::new();
    timeline.append(
        json!({"type":"plugin","pluginId":"plugin","id":"item","data":{"version":1}}),
        &options(),
    );
    timeline.append(
        json!({"type":"user_message","text":"separator"}),
        &options(),
    );
    timeline.append(
        json!({"type":"plugin","pluginId":"plugin","id":"item","data":{"version":2,"opaque":null}}),
        &options(),
    );
    assert_eq!(timeline.items().len(), 2);
    assert_eq!(timeline.rows()[0]["seqStart"], 1);
    assert_eq!(timeline.rows()[0]["seqEnd"], 3);
    assert_eq!(
        timeline.items()[0]["data"],
        json!({"version":2,"opaque":null})
    );
}

#[test]
fn search_paging_retains_every_location() {
    let items: Vec<Value> = (0..202)
        .map(|_| json!({"type":"user_message","text":"target"}))
        .collect();
    let timeline = Timeline::seed(&json!({"items":items})).unwrap();
    let first = timeline.search(&json!({"query":"target"})).unwrap();
    assert_eq!(first["locations"].as_array().unwrap().len(), 200);
    assert_eq!(first["nextCursor"], 200);
    let second = timeline
        .search(&json!({"query":"target","cursor":200}))
        .unwrap();
    assert_eq!(
        second["locations"],
        json!([{"seq":201,"role":"user","count":1},{"seq":202,"role":"user","count":1}])
    );
    assert!(second["nextCursor"].is_null());
}

#[test]
fn saved_search_decodes_only_after_cursor_and_stops_at_lookahead() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    for index in 0..402 {
        let item = if index % 2 == 0 {
            json!({"type":"assistant_message","text":"**target** target"})
        } else {
            json!({"type":"user_message","text":"target"})
        };
        timeline.append(item, &options());
    }
    timeline.persist(&path, "agent").unwrap();
    let saved = Timeline::open_saved(&path, "agent").unwrap();
    for (cursor, decodes) in [(0, 201), (200, 201), (400, 2), (402, 0)] {
        let query = json!({"query":"target","cursor":cursor});
        storage::take_read_counts();
        assert_eq!(
            saved.search(&query).unwrap(),
            timeline.search(&query).unwrap()
        );
        assert_eq!(storage::take_read_counts(), (decodes, 0));
    }
}

#[test]
fn saved_search_keeps_projection_order_for_nonmonotonic_message_ends() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut timeline = Timeline::seed(&json!({"epoch":"seed","rows":[
        {"seq":7,"timestamp":"time","item":{"type":"assistant_message","text":"target"}},
        {"seq":4,"timestamp":"time","item":{"type":"user_message","text":"target target"}},
        {"seq":3,"timestamp":"time","item":{"type":"user_message","text":"target"}},
        {"seq":7,"timestamp":"time","item":{"type":"user_message","text":"target"}}
    ]}))
    .unwrap();
    timeline.persist(&path, "agent").unwrap();
    let saved = Timeline::open_saved(&path, "agent").unwrap();
    let query = json!({"query":"target","cursor":3});
    storage::take_read_counts();
    let result = saved.search(&query).unwrap();
    assert_eq!(result, timeline.search(&query).unwrap());
    assert_eq!(
        result["locations"],
        json!([
            {"seq":7,"role":"assistant","count":1},
            {"seq":4,"role":"user","count":2},
            {"seq":7,"role":"user","count":1}
        ])
    );
    assert_eq!(storage::take_read_counts(), (3, 0));
}

#[test]
fn provider_message_identity_is_durable_without_new_sequence() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    timeline.append_persisted(&path,"agent",json!({"type":"user_message","text":"hello","clientMessageId":"client","messageId":"client"}),&options()).unwrap();
    let epoch = timeline.epoch().to_owned();
    let next = timeline.next_seq();
    timeline
        .enrich_submitted_persisted(&path, "agent", "client", "native-message")
        .unwrap();
    let recovered = Timeline::load(&path, "agent").unwrap();
    assert_eq!(recovered.epoch(), epoch);
    assert_eq!(recovered.next_seq(), next);
    assert_eq!(
        recovered.submitted_user_message("client").unwrap().unwrap()["providerMessageId"],
        "native-message"
    );
    assert_eq!(
        recovered.submitted_user_message("client").unwrap().unwrap()["item"]["messageId"],
        "client"
    );
    let invalid = directory.path().join("absent").join("checkpoint");
    std::fs::write(directory.path().join("absent"), b"not a directory").unwrap();
    assert!(
        timeline
            .enrich_submitted_persisted(&invalid, "agent", "client", "uncommitted")
            .is_err()
    );
    assert_eq!(
        timeline.submitted_user_message("client").unwrap().unwrap()["providerMessageId"],
        "native-message"
    );
}

#[test]
fn unsealed_text_recovers_across_flushes_snapshots_and_old_checkpoints() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("timeline.sqlite3");
    let mut full = Timeline::seed(&json!({"epoch":"epoch","nextSeq":7}))?;
    let answer = |text: &str| json!({"type":"assistant_message","text":text,"messageId":"reply"});
    full.append(json!({"type":"user_message","text":"prompt"}), &options());
    full.append(answer("prefix "), &options());
    full.persist(&path, "agent")?;
    let marker = json!({"revision":"native"});
    full.certify_native_revision(Some(marker.clone()))?;
    // Model an existing v1 checkpoint. Neither installing the journal nor
    // extending the row may rewrite the indexed base.
    let db = rusqlite::Connection::open(&path)?;
    db.execute_batch(
        "DROP TABLE timeline_text_tail;
         CREATE TRIGGER reject_text_rewrite BEFORE UPDATE ON timeline_rows
         BEGIN SELECT RAISE(ABORT, 'rewrote growing text'); END;",
    )?;
    let mut writer = Timeline::load(&path, "agent")?;
    assert!(writer.matches_native_revision(Some(&marker)));
    assert_eq!(writer.all_rows()?, full.all_rows()?);
    let mut append = |writer: &mut Timeline, texts: &[&str]| -> Result<()> {
        let entries = texts
            .iter()
            .map(|text| {
                let opts = json!({"turnId":"turn","timestamp":format!("time-{}", full.next_seq())});
                let item = answer(text);
                full.append(item.clone(), &opts);
                (item, opts)
            })
            .collect();
        writer.append_batch_persisted(&path, "agent", entries)?;
        assert_eq!(writer.sizes[1], storage::encoded_bytes(&writer.rows[1]));
        Ok(())
    };
    append(&mut writer, &["어"])?;
    drop(writer);
    let mut writer = Timeline::load(&path, "agent")?;
    assert!(writer.native_revision().is_none());
    append(&mut writer, &["떤", " 답\n", "\"line\"\\\0"])?;
    append(&mut writer, &[" end"])?;
    drop(writer);
    let saved = Timeline::open_saved(&path, "agent")?;
    let mut loaded = Timeline::load(&path, "agent")?;
    assert_eq!(loaded.sizes[1], storage::encoded_bytes(&full.rows[1]));
    assert_eq!(
        Timeline::saved_epoch(&path, "agent")?.as_deref(),
        Some("epoch")
    );
    assert_saved_pages(&path, &full);
    for view in [&saved, &loaded] {
        assert_eq!(view.all_rows()?, full.rows);
        assert_eq!(view.last_item()?, full.last_item()?);
        assert_eq!(
            view.last_assistant_message()?,
            full.last_assistant_message()?
        );
        assert_eq!(view.prompts()?, full.prompts()?);
        let query = json!({"query":"어떤","cursor":9});
        let hits = view.search(&query)?;
        assert_eq!(hits, full.search(&query)?);
        assert_eq!(hits["locations"][0]["seq"], full.next_seq() - 1);
        assert!(view.fork_count(Some(8)).is_err());
        assert_eq!(view.fork_count(Some(full.next_seq() - 1))?, 2);
        let mut fork = Vec::new();
        view.scan_fork_rows(Some(full.next_seq() - 1), |row| {
            fork.push(row.clone());
            Ok(true)
        })?;
        assert_eq!(fork, full.rows.iter().rev().cloned().collect::<Vec<_>>());
    }
    let before = json!({"direction":"before","cursor":{"epoch":"epoch","seq":8},"limit":1});
    storage::take_read_counts();
    assert_eq!(saved.page(&before)?, full.fetch(&before));
    assert_eq!(storage::take_read_counts(), (1, 1));
    db.execute_batch("DROP TRIGGER reject_text_rewrite")?;
    let closing = json!({"type":"assistant_message","text":"","ompRequest":{"totalTokens":22}});
    loaded.append_persisted(&path, "agent", closing.clone(), &options())?;
    assert_eq!(saved.all_rows()?, full.rows);
    full.append(closing, &options());
    assert_eq!(Timeline::load(&path, "agent")?.all_rows()?, full.rows);
    Ok(())
}

#[test]
fn incomplete_text_journal_is_not_served_or_discarded() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    for text in ["base", " missing", " suffix"] {
        timeline.append_persisted(
            &path,
            "agent",
            json!({"type":"assistant_message","text":text}),
            &options(),
        )?;
    }
    drop(timeline);
    let connection = rusqlite::Connection::open(&path)?;
    connection.execute("DELETE FROM timeline_text_tail WHERE start_seq = 2", [])?;
    assert!(Timeline::load(&path, "agent").is_err());
    assert!(Timeline::fetch_saved(&path, "agent", &json!({"limit":1})).is_err());
    let next: i64 =
        connection.query_row("SELECT next_seq FROM timeline_metadata", [], |r| r.get(0))?;
    assert_eq!(next, 4);
    Ok(())
}

#[test]
fn incremental_commits_write_only_changed_projection_rows() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut timeline = interleaved();
    timeline.persist(&path, "agent").unwrap();
    let database = rusqlite::Connection::open(&path).unwrap();
    database
        .execute_batch(
            "CREATE TABLE row_writes(position INTEGER);
         CREATE TRIGGER record_row_insert AFTER INSERT ON timeline_rows
         BEGIN INSERT INTO row_writes VALUES (new.position); END;
         CREATE TRIGGER record_row_update AFTER UPDATE ON timeline_rows
         BEGIN INSERT INTO row_writes VALUES (new.position); END;",
        )
        .unwrap();
    timeline
        .append_persisted(&path, "agent", tool("failed"), &options())
        .unwrap();
    timeline
        .append_persisted(
            &path,
            "agent",
            json!({"type":"assistant_message","text":"a"}),
            &options(),
        )
        .unwrap();
    timeline
        .append_persisted(
            &path,
            "agent",
            json!({"type":"assistant_message","text":"b"}),
            &options(),
        )
        .unwrap();
    timeline
        .append_persisted(
            &path,
            "agent",
            json!({"type":"user_message","text":"hello","clientMessageId":"client"}),
            &options(),
        )
        .unwrap();
    let next_seq = timeline.next_seq();
    timeline
        .enrich_submitted_persisted(&path, "agent", "client", "provider")
        .unwrap();
    assert_eq!(timeline.next_seq(), next_seq);
    let mut statement = database
        .prepare("SELECT position FROM row_writes ORDER BY rowid")
        .unwrap();
    let positions: Vec<i64> = statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(positions, vec![0, 2, 2, 3, 3]);
    assert_eq!(timeline.items()[2]["text"], "ab");
    let expected = timeline.fetch(&json!({"limit":0}));
    assert_saved_pages(&path, &timeline);
    drop(timeline);
    assert_eq!(
        Timeline::load(&path, "agent")
            .unwrap()
            .fetch(&json!({"limit":0})),
        expected
    );
}

#[test]
fn failed_sqlite_commit_rolls_back_rows_metadata_and_memory() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut timeline = interleaved();
    timeline.append(
        json!({"type":"user_message","text":"hello","clientMessageId":"client"}),
        &options(),
    );
    timeline.append(
        json!({"type":"assistant_message","text":"start"}),
        &options(),
    );
    timeline.persist(&path, "agent").unwrap();
    let before = timeline.fetch(&json!({"limit":0}));
    let database = rusqlite::Connection::open(&path).unwrap();
    // The row statement has already succeeded when this trigger aborts metadata.
    database
        .execute_batch(
            "CREATE TRIGGER fail_metadata BEFORE UPDATE ON timeline_metadata
         BEGIN SELECT RAISE(ABORT, 'injected commit failure'); END;",
        )
        .unwrap();
    for item in [
        json!({"type":"assistant_message","text":"uncommitted"}),
        tool("failed"),
        json!({"type":"user_message","text":"uncommitted","clientMessageId":"new-client"}),
    ] {
        assert!(
            timeline
                .append_persisted(&path, "agent", item, &options())
                .is_err()
        );
        assert_eq!(timeline.fetch(&json!({"limit":0})), before);
        assert_eq!(
            Timeline::fetch_saved(&path, "agent", &json!({"limit":0})).unwrap(),
            before
        );
        assert_eq!(
            Timeline::load(&path, "agent")
                .unwrap()
                .fetch(&json!({"limit":0})),
            before
        );
    }
    assert!(
        timeline
            .submitted_user_message("new-client")
            .unwrap()
            .is_none()
    );
    assert!(
        timeline
            .enrich_submitted_persisted(&path, "agent", "client", "uncommitted")
            .is_err()
    );
    assert_eq!(timeline.fetch(&json!({"limit":0})), before);
    assert_eq!(
        Timeline::fetch_saved(&path, "agent", &json!({"limit":0})).unwrap(),
        before
    );
    database
        .execute_batch("DROP TRIGGER fail_metadata")
        .unwrap();
    timeline
        .append_persisted(&path, "agent", tool("completed"), &options())
        .unwrap();
    timeline
        .enrich_submitted_persisted(&path, "agent", "client", "committed")
        .unwrap();
    let expected = timeline.fetch(&json!({"limit":0}));
    assert_saved_pages(&path, &timeline);
    drop(timeline);
    let recovered = Timeline::load(&path, "agent").unwrap();
    assert_eq!(recovered.fetch(&json!({"limit":0})), expected);
    assert_eq!(
        recovered.submitted_user_message("client").unwrap().unwrap()["providerMessageId"],
        "committed"
    );
}

#[test]
fn full_history_replacement_is_atomic_with_an_existing_connection() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut current = interleaved();
    for text in ["old", " open suffix"] {
        current
            .append_persisted(
                &path,
                "agent",
                json!({"type":"assistant_message","text":text}),
                &options(),
            )
            .unwrap();
    }
    let before = current.fetch(&json!({"limit":0}));
    let old_epoch = current.epoch().to_owned();
    let mut replacement = Timeline::new();
    replacement.append(
        json!({"type":"user_message","text":"full native history","clientMessageId":"native"}),
        &options(),
    );
    replacement.append(
        json!({"type":"assistant_message","text":"restored response"}),
        &options(),
    );
    let database = rusqlite::Connection::open(&path).unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER fail_replacement BEFORE UPDATE ON timeline_metadata
         BEGIN SELECT RAISE(ABORT, 'injected replacement failure'); END;",
        )
        .unwrap();
    assert!(replacement.persist(&path, "agent").is_err());
    assert_eq!(current.fetch(&json!({"limit":0})), before);
    assert_eq!(
        Timeline::load(&path, "agent")
            .unwrap()
            .fetch(&json!({"limit":0})),
        before
    );
    assert_eq!(
        Timeline::fetch_saved(&path, "agent", &json!({"limit":0})).unwrap(),
        before
    );
    database
        .execute_batch("DROP TRIGGER fail_replacement")
        .unwrap();
    replacement.persist(&path, "agent").unwrap();
    current = replacement;
    assert_ne!(current.epoch(), old_epoch);
    current
        .append_persisted(
            &path,
            "agent",
            json!({"type":"assistant_message","text":" continued"}),
            &options(),
        )
        .unwrap();
    current
        .enrich_submitted_persisted(&path, "agent", "native", "provider")
        .unwrap();
    let expected = current.fetch(&json!({"limit":0}));
    assert_saved_pages(&path, &current);
    drop(current);
    let recovered = Timeline::load(&path, "agent").unwrap();
    assert_eq!(recovered.fetch(&json!({"limit":0})), expected);
    assert_eq!(recovered.rows().len(), 2);
    assert_eq!(recovered.items()[1]["text"], "restored response continued");
    assert_eq!(
        recovered.fetch(&json!({"cursor":{"epoch":old_epoch,"seq":1}}))["reset"],
        true
    );
}

#[cfg(unix)]
#[test]
fn sqlite_checkpoint_and_live_sidecars_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    timeline
        .append_persisted(
            &path,
            "agent",
            json!({"type":"user_message","text":"private"}),
            &options(),
        )
        .unwrap();
    for name in [
        "timeline.sqlite3",
        "timeline.sqlite3-wal",
        "timeline.sqlite3-shm",
    ] {
        let mode = std::fs::metadata(directory.path().join(name))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{name}");
    }
}

#[test]
fn failed_empty_replacement_retries_before_incremental_append() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut original = interleaved();
    original.persist(&path, "agent").unwrap();
    let database = rusqlite::Connection::open(&path).unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER fail_replacement BEFORE UPDATE ON timeline_metadata
         BEGIN SELECT RAISE(ABORT, 'injected empty replacement failure'); END;",
        )
        .unwrap();
    let mut replacement = Timeline::new();
    assert!(replacement.persist(&path, "agent").is_err());
    assert_eq!(
        Timeline::load(&path, "agent").unwrap().rows(),
        original.rows()
    );
    database
        .execute_batch("DROP TRIGGER fail_replacement")
        .unwrap();
    replacement
        .append_persisted(
            &path,
            "agent",
            json!({"type":"user_message","text":"new history"}),
            &options(),
        )
        .unwrap();
    replacement.append(
        json!({"type":"assistant_message","text":"buffered"}),
        &options(),
    );
    replacement
        .append_persisted(
            &path,
            "agent",
            json!({"type":"assistant_message","text":" committed"}),
            &options(),
        )
        .unwrap();
    let recovered = Timeline::load(&path, "agent").unwrap();
    assert_eq!(
        recovered.fetch(&json!({"limit":0})),
        replacement.fetch(&json!({"limit":0}))
    );
    assert_eq!(recovered.rows().len(), 2);
    assert_eq!(recovered.items()[1]["text"], "buffered committed");
}

fn assert_saved_pages(path: &Path, timeline: &Timeline) {
    for direction in ["tail", "before", "after"] {
        for limit in [0, 1, 2, 200] {
            let options = json!({"direction":direction,"limit":limit});
            assert_eq!(
                Timeline::fetch_saved(path, "agent", &options).unwrap(),
                timeline.fetch(&options),
                "{options}"
            );
            for epoch in [timeline.epoch(), "stale"] {
                for seq in [
                    -1,
                    0,
                    1,
                    2,
                    3,
                    timeline.next_seq() - 1,
                    timeline.next_seq(),
                    timeline.next_seq() + 1,
                ] {
                    let options = json!({"direction":direction,"limit":limit,"cursor":{"epoch":epoch,"seq":seq}});
                    assert_eq!(
                        Timeline::fetch_saved(path, "agent", &options).unwrap(),
                        timeline.fetch(&options),
                        "{options}"
                    );
                }
            }
        }
    }
}

#[test]
fn saved_page_index_preserves_overlapping_ranges_retention_and_empty_boundaries() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut timeline = Timeline::seed(&json!({
        "epoch":"ranges",
        "rows":[
            {"seq":9,"seqStart":4,"seqEnd":9,"sourceSeqRanges":[{"startSeq":4,"endSeq":5},{"startSeq":8,"endSeq":9}],
             "timestamp":"time","item":{"type":"user_message","text":"first"}},
            {"seq":7,"seqStart":5,"seqEnd":7,"sourceSeqRanges":[{"startSeq":5,"endSeq":7}],
             "timestamp":"time","item":{"type":"user_message","text":"overlap"}},
            {"seq":10,"seqStart":10,"seqEnd":10,"sourceSeqRanges":[{"startSeq":10,"endSeq":10}],
             "timestamp":"time","item":{"type":"user_message","text":"last"}}
        ]
    })).unwrap();
    timeline.persist(&path, "agent").unwrap();
    assert_saved_pages(&path, &timeline);
    let mut empty = Timeline::new();
    empty.persist(&path, "agent").unwrap();
    assert_saved_pages(&path, &empty);
}

#[test]
#[ignore = "explicit saved timeline page timing"]
fn perf_saved_before_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    let opts = options();
    for seq in 1..=8192 {
        timeline.append(json!({"type":"user_message","text":seq.to_string()}), &opts);
    }
    let request =
        json!({"direction":"before","cursor":{"epoch":timeline.epoch(),"seq":8000},"limit":20});
    let expected = timeline.fetch(&request);
    timeline.persist(&path, "agent").unwrap();
    for _ in 0..5 {
        storage::take_read_counts();
        let start = std::time::Instant::now();
        let actual = Timeline::fetch_saved(&path, "agent", &request).unwrap();
        eprintln!(
            "saved 20 of 8192: {:?}, decoded/metadata {:?}",
            start.elapsed(),
            storage::take_read_counts()
        );
        assert_eq!(actual, expected);
    }
}

#[test]
#[ignore = "explicit saved reconnect page timing"]
fn perf_saved_after_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    let opts = options();
    for seq in 1..=8192 {
        timeline.append(json!({"type":"user_message","text":seq.to_string()}), &opts);
    }
    let request =
        json!({"direction":"after","cursor":{"epoch":timeline.epoch(),"seq":8184},"limit":2});
    let expected = timeline.fetch(&request);
    timeline.persist(&path, "agent").unwrap();
    for _ in 0..5 {
        storage::take_read_counts();
        let start = std::time::Instant::now();
        let actual = Timeline::fetch_saved(&path, "agent", &request).unwrap();
        let elapsed = start.elapsed();
        eprintln!(
            "saved after 2 of 8192: {elapsed:?}, decoded/metadata {:?}",
            storage::take_read_counts()
        );
        assert_eq!(actual, expected);
    }
}

#[test]
#[ignore = "saved pages around the start, middle and end of a checkpoint"]
fn perf_saved_distant_cursors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    let opts = options();
    for seq in 1..=8192 {
        timeline.append(json!({"type":"user_message","text":seq.to_string()}), &opts);
    }
    timeline.persist(&path, "agent").unwrap();
    for (direction, seq) in [
        ("after", 0),
        ("after", 4096),
        ("before", 4),
        ("before", 4096),
    ] {
        let request =
            json!({"direction":direction,"cursor":{"epoch":timeline.epoch(),"seq":seq},"limit":2});
        let expected = timeline.fetch(&request);
        for _ in 0..5 {
            storage::take_read_counts();
            let start = std::time::Instant::now();
            let actual = Timeline::fetch_saved(&path, "agent", &request).unwrap();
            let elapsed = start.elapsed();
            eprintln!(
                "saved {direction} at {seq}/8192: {elapsed:?}, decoded/metadata {:?}",
                storage::take_read_counts()
            );
            assert_eq!(actual, expected);
        }
    }
}

#[test]
fn omp_request_suffix_does_not_hide_the_last_answer_or_escape_the_turn_boundary() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("timeline.sqlite3");
    let mut full = Timeline::new();
    full.append(
        json!({"type":"assistant_message","text":"answer","messageId":"m"}),
        &options(),
    );
    for _ in 0..RESIDENT_ROWS {
        full.append(json!({"type":"user_message","text":"steer"}), &options());
    }
    full.append(
        json!({"type":"assistant_message","text":"","messageId":"m",
        "ompRequest":{"totalTokens":72}}),
        &options(),
    );
    full.persist(&path, "agent")?;
    let loaded = Timeline::load(&path, "agent")?;
    let saved = Timeline::open_saved(&path, "agent")?;
    for view in [&full, &loaded, &saved] {
        assert_eq!(view.last_assistant_message()?.as_deref(), Some("answer"));
        assert_eq!(view.last_assistant_message_from(1)?, None);
        assert_eq!(view.last_item()?.unwrap()["ompRequest"]["totalTokens"], 72);
    }
    Ok(())
}

#[test]
fn a_turn_ending_in_accounting_does_not_reuse_the_previous_answer() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("timeline.sqlite3");
    let turn = |id: &str| json!({"timestamp":"2026-10-01T00:00:00.000Z","turnId":id});
    let suffix = json!({"type":"assistant_message","text":" \n","ompRequest":{"totalTokens":9}});
    let mut full = Timeline::new();
    full.append(json!({"type":"user_message","text":"first"}), &turn("a"));
    full.append(
        json!({"type":"assistant_message","text":"answer a"}),
        &turn("a"),
    );
    full.append(json!({"type":"user_message","text":"second"}), &turn("b"));
    for i in 0..RESIDENT_ROWS {
        full.append(
            json!({"type":"tool_call","callId":format!("c{i}"),"name":"read","status":"completed"}),
            &turn("b"),
        );
    }
    full.append(suffix.clone(), &turn("b"));
    full.persist(&path, "agent")?;
    let loaded = Timeline::load(&path, "agent")?;
    let saved = Timeline::open_saved(&path, "agent")?;
    for view in [&full, &loaded, &saved] {
        assert_eq!(view.last_assistant_message()?, None);
    }
    full.append(
        json!({"type":"assistant_message","text":"answer b"}),
        &turn("b"),
    );
    full.append(json!({"type":"user_message","text":"steer"}), &turn("b"));
    full.append(suffix, &turn("b"));
    assert_eq!(full.last_assistant_message()?.as_deref(), Some("answer b"));
    Ok(())
}

#[test]
fn projected_size_and_repair_answer_use_positions_not_source_sequences() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("timeline.sqlite3");
    let opts = options();
    let mut full = Timeline::new();
    full.append(
        json!({"type":"tool_call","callId":"build","status":"running"}),
        &opts,
    );
    full.append(
        json!({"type":"assistant_message","text":"first answer"}),
        &opts,
    );
    for _ in 0..RESIDENT_ROWS + 4 {
        full.append(json!({"type":"user_message","text":"retry"}), &opts);
    }
    full.append(
        json!({"type":"tool_call","callId":"build","status":"completed"}),
        &opts,
    );
    let count = full.items().len();
    assert!(count < (full.next_seq() - 1) as usize);
    full.persist(&path, "agent").unwrap();
    let loaded = Timeline::load(&path, "agent").unwrap();
    for (sql, expected) in [
        (
            "UPDATE timeline_rows SET row_json=json_set(row_json,'$.timestamp',null) WHERE position=0",
            false,
        ),
        (
            "UPDATE timeline_rows SET row_json=json_set(row_json,'$.timestamp','fixed') WHERE position=0",
            true,
        ),
    ] {
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(sql, [])
            .unwrap();
        let snapshot = Timeline::open_saved(&path, "agent").unwrap();
        assert_eq!(snapshot.checked_len().is_ok(), expected);
        assert_eq!(snapshot.all_items().is_ok(), expected);
    }
    let saved = Timeline::open_saved(&path, "agent").unwrap();
    for view in [&full, &loaded, &saved] {
        assert_eq!(view.checked_len().unwrap(), count);
        assert_eq!(
            view.last_assistant_message_from(1).unwrap().as_deref(),
            Some("first answer")
        );
        for after in [2, count, count + 1] {
            assert_eq!(view.last_assistant_message_from(after).unwrap(), None);
        }
    }
    full.append(json!({"type":"assistant_message","text":"repaired"}), &opts);
    assert_eq!(
        full.last_assistant_message_from(count).unwrap().as_deref(),
        Some("repaired")
    );
}

#[test]
fn saved_after_keeps_late_tools_and_disordered_ranges_across_span_cutoff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.sqlite3");
    let rows: Vec<_> = (1..=96).map(|i| {
        let start = 1 + (i * 47) % 96;
        let end = if i % 3 == 0 { start + (i % 11) * 4 + 1 } else { start };
        json!({"seq":end,"seqStart":start,"seqEnd":end,"item":{"type":"user_message","text":i.to_string()},
            "timestamp":"time","sourceSeqRanges":[{"startSeq":end,"endSeq":end},{"startSeq":start,"endSeq":start}]})
    }).collect();
    let mut full = Timeline::seed(&json!({"epoch":"spans","rows":rows})).unwrap();
    full.persist(&path, "agent").unwrap();
    let snapshot = Timeline::open_saved(&path, "agent").unwrap();
    for seq in (0..=132).step_by(3) {
        for limit in [1, 2, 8, 16] {
            let page =
                json!({"direction":"after","cursor":{"epoch":"spans","seq":seq},"limit":limit});
            assert_eq!(snapshot.page(&page).unwrap(), full.fetch(&page), "{page}");
        }
    }
}

#[test]
#[ignore = "saved projection count; includes opening and validating the checkpoint header"]
fn perf_saved_projection_count() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("timeline.sqlite3");
    let opts = options();
    let mut timeline = Timeline::new();
    for n in 0..4096 {
        timeline.append(
            json!({"type":"user_message","text":format!("prompt {n}")}),
            &opts,
        );
    }
    timeline.persist(&path, "agent").unwrap();
    for trial in 0..5 {
        for materialize in [trial % 2 == 0, trial % 2 != 0] {
            storage::take_read_counts();
            let start = std::time::Instant::now();
            let saved = Timeline::open_saved(&path, "agent").unwrap();
            let count = if materialize {
                saved.all_items().unwrap().len()
            } else {
                saved.checked_len().unwrap()
            };
            let elapsed = start.elapsed();
            let (decoded, _) = storage::take_read_counts();
            eprintln!("saved count materialize={materialize}: {elapsed:?}, decoded {decoded}");
            assert_eq!(count, 4096);
            assert_eq!(decoded, if materialize { count } else { 0 });
        }
    }
    let db = rusqlite::Connection::open(&path).unwrap();
    for _ in 0..5 {
        db.execute_batch("DROP INDEX timeline_wide_spans; DROP INDEX timeline_invalid_items")
            .unwrap();
        let start = std::time::Instant::now();
        let saved = Timeline::open_saved(&path, "agent").unwrap();
        let elapsed = start.elapsed();
        assert_eq!(saved.checked_len().unwrap(), 4096);
        eprintln!("one-time projection index upgrade, 4096 rows: {elapsed:?}");
    }
}

#[test]
fn saved_after_uses_first_qualifying_range_and_preserves_display_order() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    type InputRow = (i64, i64, i64, &'static [(i64, i64)]);
    let inputs: &[InputRow] = &[
        (12, 4, 12, &[(12, 12), (4, 8)]),
        (11, 9, 11, &[(9, 11)]),
        (8, 7, 8, &[(7, 8)]),
        (9, 7, 9, &[(7, 9)]),
        (15, 14, 21, &[(14, 21)]), // Range reaches past the checkpoint's max.
        (15, 4, 19, &[(4, 5), (18, 19)]), // Both sides of the catch-up window.
        (15, 16, 17, &[(16, 17)]), // Wholly beyond max.
        (2, 1, 2, &[(1, 2)]),      // Wholly before min.
    ];
    let rows: Vec<_> = inputs
        .iter()
        .enumerate()
        .map(|(position, &(seq, start, end, ranges))| {
            let ranges: Vec<_> = ranges
                .iter()
                .map(|&(a, b)| json!({"startSeq":a,"endSeq":b}))
                .collect();
            json!({"seq":seq,"seqStart":start,"seqEnd":end,"sourceSeqRanges":ranges,
                "timestamp":"time","item":{"type":"user_message","position":position}})
        })
        .collect();
    let mut timeline = Timeline::seed(&json!({"epoch":"ranges","rows":rows})).unwrap();
    timeline.persist(&path, "agent").unwrap();
    let saved = Timeline::open_saved(&path, "agent").unwrap();
    for (seq, limit, positions, bounds, metadata) in [
        (3, 1, &[5][..], (Some(4), Some(5), true), 6),
        (5, 1, &[2][..], (None, None, false), 6), // Gap at 6, despite more eligible rows.
        (5, 2, &[2, 3][..], (None, None, false), 6),
        (5, 3, &[1, 2, 3][..], (None, None, false), 6),
        (5, 4, &[0, 1, 2, 3][..], (Some(6), Some(12), true), 6),
        (5, 5, &[0, 1, 2, 3, 4][..], (Some(6), Some(12), true), 6),
        (13, 1, &[4][..], (Some(14), Some(15), false), 2),
        (15, 1, &[][..], (None, None, false), 0),
        (i64::MAX, 1, &[][..], (None, None, false), 0),
    ] {
        let page = json!({"direction":"after","cursor":{"epoch":"ranges","seq":seq},"limit":limit});
        storage::take_read_counts();
        let actual = saved.page(&page).unwrap();
        assert_eq!(actual, timeline.fetch(&page), "{page}");
        let (decoded, visited) = storage::take_read_counts();
        assert_eq!(decoded, positions.len());
        assert!(visited <= metadata, "{page}: {visited} metadata entries");
        let selected: Vec<_> = actual["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["item"]["position"].as_i64().unwrap())
            .collect();
        assert_eq!(selected, positions, "{page}");
        assert_eq!(
            (
                actual["startSeq"].as_i64(),
                actual["endSeq"].as_i64(),
                actual["hasNewer"].as_bool().unwrap()
            ),
            bounds,
            "{page}"
        );
    }
}

#[test]
fn saved_before_decodes_only_page_rows_even_with_nonmonotonic_starts() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let rows: Vec<_> = [(4, 4)]
        .into_iter()
        .chain((20..620).map(|seq| (seq, seq)))
        .chain([(7, 100), (11, 11), (5, 5), (9, 9), (13, 13)])
        .map(|(start, end)| {
            json!({
                "seq":end,"seqStart":start,"seqEnd":end,
                "sourceSeqRanges":[{"startSeq":start,"endSeq":end}],
                "timestamp":"time","item":{"type":"user_message","text":start.to_string()}
            })
        })
        .collect();
    let mut timeline = Timeline::seed(&json!({"epoch":"ranges","rows":rows})).unwrap();
    timeline.persist(&path, "agent").unwrap();
    let saved = Timeline::open_saved(&path, "agent").unwrap();
    for (seq, limit, count) in [
        (i64::MIN, 1, 0),
        (5, 1, 1), // A full page, but no other eligible row.
        (7, 1, 1),
        (10, 2, 2),
        (10, 4, 4), // Includes a row whose end is above the cursor.
        (10, u64::MAX, 4),
        (i64::MAX, 2, 2),
    ] {
        let page =
            json!({"direction":"before","cursor":{"epoch":"ranges","seq":seq},"limit":limit});
        storage::take_read_counts();
        assert_eq!(saved.page(&page).unwrap(), timeline.fetch(&page), "{page}");
        assert_eq!(storage::take_read_counts(), (count, count), "{page}");
    }
}

#[test]
fn saved_tail_visits_only_the_window_and_overlap_anchors() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    for _ in 0..600 {
        timeline.append(json!({"type":"user_message","text":"history"}), &options());
    }
    timeline.persist(&path, "agent").unwrap();
    for limit in [1, 40] {
        let page = json!({"limit":limit});
        storage::take_read_counts();
        assert_eq!(
            Timeline::fetch_saved(&path, "agent", &page).unwrap(),
            timeline.fetch(&page)
        );
        assert_eq!(storage::take_read_counts(), (limit, limit + 1));
    }

    timeline
        .append_persisted(&path, "agent", tool("running"), &options())
        .unwrap();
    for _ in 0..5 {
        timeline
            .append_persisted(
                &path,
                "agent",
                json!({"type":"user_message","text":"gap"}),
                &options(),
            )
            .unwrap();
    }
    timeline
        .append_persisted(&path, "agent", tool("completed"), &options())
        .unwrap();
    let page = json!({"limit":1});
    storage::take_read_counts();
    assert_eq!(
        Timeline::fetch_saved(&path, "agent", &page).unwrap(),
        timeline.fetch(&page)
    );
    assert_eq!(storage::take_read_counts(), (6, 8));
}

#[test]
fn saved_tail_follows_a_long_chain_of_overlapping_tools() {
    // Each call completes after the next one starts, so the newest row's
    // window reaches back through every earlier call.
    let call = |index: usize, status: &str| {
        json!({"type":"tool_call","callId":format!("call-{index}"),"name":"read",
            "status":status,"detail":{"type":"read","filePath":"file"}})
    };
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    for _ in 0..30 {
        timeline.append(json!({"type":"user_message","text":"before"}), &options());
    }
    timeline.append(call(0, "running"), &options());
    for index in 1..40 {
        timeline.append(call(index, "running"), &options());
        timeline.append(call(index - 1, "completed"), &options());
    }
    timeline.append(call(39, "completed"), &options());
    timeline.persist(&path, "agent").unwrap();
    for limit in [1, 3, 39, 41] {
        let page = json!({"limit":limit});
        let saved = Timeline::fetch_saved(&path, "agent", &page).unwrap();
        assert_eq!(saved, timeline.fetch(&page), "{page}");
        assert_eq!(saved["rows"].as_array().unwrap().len(), limit.max(40));
    }
}

#[test]
fn legacy_checkpoint_page_upgrade_preserves_snapshot_and_checks_skipped_metadata() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    for _ in 0..12 {
        timeline.append(json!({"type":"user_message","text":"history"}), &options());
    }
    timeline.persist(&path, "agent").unwrap();
    let database = rusqlite::Connection::open(&path).unwrap();
    database
        .execute_batch(
            "DROP TRIGGER timeline_page_insert;
         DROP TRIGGER timeline_page_update;
         DROP TRIGGER timeline_page_delete;
         DROP INDEX timeline_rows_end;
         DROP INDEX timeline_rows_search;
         DROP INDEX timeline_wide_spans;
         DROP INDEX timeline_invalid_items;
         DROP TABLE timeline_page_state;
         DROP TABLE timeline_invalid_page_rows;
         BEGIN IMMEDIATE;",
        )
        .unwrap();
    let page = json!({"limit":1});
    let expected = timeline.fetch(&page);
    storage::take_read_counts();
    assert_eq!(
        Timeline::saved_epoch(&path, "agent").unwrap().as_deref(),
        Some(timeline.epoch())
    );
    assert_eq!(storage::take_read_counts(), (0, 0));
    // A held write lock prevents the additive upgrade, not the read.
    assert_eq!(
        Timeline::fetch_saved(&path, "agent", &page).unwrap(),
        expected
    );
    assert_eq!(storage::take_read_counts(), (1, 12));
    let before =
        json!({"direction":"before","cursor":{"epoch":timeline.epoch(),"seq":10},"limit":1});
    assert_eq!(
        Timeline::fetch_saved(&path, "agent", &before).unwrap(),
        timeline.fetch(&before)
    );
    assert_eq!(storage::take_read_counts(), (1, 12));
    let after = json!({"direction":"after","cursor":{"epoch":timeline.epoch(),"seq":10},"limit":1});
    assert_eq!(
        Timeline::fetch_saved(&path, "agent", &after).unwrap(),
        timeline.fetch(&after)
    );
    assert_eq!(storage::take_read_counts(), (1, 12));
    database.execute_batch("ROLLBACK").unwrap();

    assert_eq!(
        Timeline::fetch_saved(&path, "agent", &page).unwrap(),
        expected
    );
    assert_eq!(storage::take_read_counts(), (1, 2));
    assert_eq!(
        Timeline::fetch_saved(&path, "agent", &after).unwrap(),
        timeline.fetch(&after)
    );
    assert_eq!(storage::take_read_counts(), (1, 1));
    assert_eq!(
        Timeline::open_saved(&path, "agent")
            .unwrap()
            .all_rows()
            .unwrap(),
        timeline.rows
    );
    database.execute(
        "UPDATE timeline_rows SET row_json = json_set(row_json, '$.sourceSeqRanges', json('[{}]')) WHERE position = 0",
        [],
    ).unwrap();
    storage::take_read_counts();
    assert_eq!(
        Timeline::saved_epoch(&path, "agent").unwrap().as_deref(),
        Some(timeline.epoch())
    );
    assert_eq!(storage::take_read_counts(), (0, 0));
    assert!(Timeline::fetch_saved(&path, "agent", &page).is_err());
}

#[test]
fn saved_page_index_tracks_row_writes_and_transaction_rollback() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut timeline = interleaved();
    timeline.persist(&path, "agent").unwrap();
    let mut database = rusqlite::Connection::open(&path).unwrap();
    timeline.append(tool("failed"), &options());
    timeline.append(json!({"type":"user_message","text":"insert"}), &options());
    {
        let transaction = database.transaction().unwrap();
        // SQLite maintains the indexes in the row transaction.
        for (position, row) in timeline.rows.iter().enumerate() {
            transaction
                .execute(
                    "INSERT INTO timeline_rows(position, row_json) VALUES (?1, ?2) \
                 ON CONFLICT(position) DO UPDATE SET row_json = excluded.row_json",
                    rusqlite::params![position as i64, row.to_string()],
                )
                .unwrap();
        }
        transaction
            .execute(
                "UPDATE timeline_metadata SET epoch = ?1, next_seq = ?2, min_seq = ?3 WHERE id = 1",
                rusqlite::params![timeline.epoch, timeline.next_seq, timeline.min_seq],
            )
            .unwrap();
        transaction.commit().unwrap();
    }
    assert_saved_pages(&path, &timeline);
    {
        let transaction = database.transaction().unwrap();
        transaction
            .execute("DELETE FROM timeline_rows", [])
            .unwrap();
        transaction.rollback().unwrap();
    }
    assert_saved_pages(&path, &timeline);
    let empty = Timeline::new();
    {
        let transaction = database.transaction().unwrap();
        transaction
            .execute("DELETE FROM timeline_rows", [])
            .unwrap();
        transaction
            .execute(
                "UPDATE timeline_metadata SET epoch = ?1, next_seq = ?2, min_seq = ?3 WHERE id = 1",
                rusqlite::params![empty.epoch, empty.next_seq, empty.min_seq],
            )
            .unwrap();
        transaction.commit().unwrap();
    }
    assert_saved_pages(&path, &empty);
}

#[test]
fn saved_page_index_rejects_corrupt_current_metadata() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut timeline = interleaved();
    timeline.append(json!({"type":"user_message","text":"new"}), &options());
    timeline.persist(&path, "agent").unwrap();
    let database = rusqlite::Connection::open(&path).unwrap();
    let original = timeline.rows[0].clone();
    let before = json!({"direction":"before","cursor":{"epoch":"epoch","seq":3},"limit":1});
    let after = json!({"direction":"after","cursor":{"epoch":"epoch","seq":3},"limit":1});
    for (field, invalid) in [
        ("seqStart", json!(null)),
        ("seqStart", json!("1")),
        ("seqEnd", json!(0)),
        ("sourceSeqRanges", json!({})),
        ("sourceSeqRanges", json!([])),
        ("sourceSeqRanges", json!([{"startSeq":1,"endSeq":"3"}])),
        ("sourceSeqRanges", json!([{"startSeq":3,"endSeq":1}])),
    ] {
        let mut corrupt = original.clone();
        corrupt[field] = invalid;
        database
            .execute(
                "UPDATE timeline_rows SET row_json = ?1 WHERE position = 0",
                [corrupt.to_string()],
            )
            .unwrap();
        assert!(Timeline::fetch_saved(&path, "agent", &after).is_err());
        assert!(Timeline::fetch_saved(&path, "agent", &before).is_err());
        assert!(Timeline::load(&path, "agent").is_err());
    }
    database.execute(
        "UPDATE timeline_rows SET row_json = json_set(?1, '$.sourceSeqRanges', json('[{}]')) WHERE position = 0",
        [original.to_string()],
    ).unwrap();
    assert!(
        Timeline::fetch_saved(
            &path,
            "agent",
            &json!({"direction":"after","cursor":{"epoch":"epoch","seq":3}})
        )
        .is_err()
    );
    assert!(Timeline::fetch_saved(&path, "agent", &before).is_err());
    assert!(Timeline::load(&path, "agent").is_err());

    // An older candidate needs valid metadata, but its body is not read.
    database
        .execute(
            "UPDATE timeline_rows SET row_json = json_set(?1, '$.timestamp', 0) WHERE position = 0",
            [original.to_string()],
        )
        .unwrap();
    assert_eq!(
        Timeline::fetch_saved(&path, "agent", &before).unwrap(),
        timeline.fetch(&before)
    );
    let selects_corrupt =
        json!({"direction":"before","cursor":{"epoch":"epoch","seq":2},"limit":1});
    assert!(Timeline::fetch_saved(&path, "agent", &selects_corrupt).is_err());

    // A negative position can hide a gap from the maximum/count check alone.
    database
        .execute(
            "UPDATE timeline_rows SET row_json = ?1 WHERE position = 0",
            [original.to_string()],
        )
        .unwrap();
    database
        .execute_batch(
            "PRAGMA ignore_check_constraints = ON;
         UPDATE timeline_rows SET position = -1 WHERE position = 0;",
        )
        .unwrap();
    assert!(Timeline::fetch_saved(&path, "agent", &before).is_err());
}

#[test]
fn history_recovery_preserves_notices_without_guessing_user_message_identity() {
    use crate::providers::api::HistoryCoverage;
    let mut previous = Timeline::new();
    previous.append(
        json!({"type":"notification","level":"info","message":"daemon notice"}),
        &options(),
    );
    previous.append(json!({"type":"user_message","text":"same text","messageId":"client-id","clientMessageId":"client-id"}), &options());
    previous
        .enrich_submitted_user_message("client-id", "native-id")
        .unwrap();
    let before = previous.fetch(&json!({"limit":0}));
    let mut uncorrelated = Timeline::new();
    uncorrelated.append(
        json!({"type":"user_message","text":"same text","messageId":"different-id"}),
        &options(),
    );
    assert!(
        !uncorrelated
            .reconcile_history(&previous, HistoryCoverage::Complete, false)
            .unwrap()
    );
    let mut replacement = Timeline::new();
    replacement.append(
        json!({"type":"user_message","text":"older","messageId":"older-id"}),
        &options(),
    );
    replacement.append(
        json!({"type":"user_message","text":"same text","messageId":"native-id"}),
        &options(),
    );
    assert!(
        !replacement
            .reconcile_history(&previous, HistoryCoverage::Unverified, false)
            .unwrap()
    );
    assert_eq!(previous.fetch(&json!({"limit":0})), before);
    assert!(
        replacement
            .reconcile_history(&previous, HistoryCoverage::Complete, false)
            .unwrap()
    );
    let rows = replacement.rows();
    assert_eq!(rows[0]["item"]["messageId"], "older-id");
    assert_eq!(rows[1]["item"], previous.rows()[0]["item"]);
    assert_eq!(rows[2]["item"]["messageId"], "client-id");
    assert_eq!(rows[2]["providerMessageId"], "native-id");
    assert!(
        rows.windows(2)
            .all(|pair| pair[0]["seqEnd"].as_i64() < pair[1]["seqStart"].as_i64())
    );
    let last_seq = rows.last().unwrap()["seqEnd"].as_i64().unwrap();
    let appended = replacement.append(
        json!({"type":"assistant_message","text":"next"}),
        &options(),
    );
    assert_eq!(appended["seq"].as_i64(), Some(last_seq + 1));
}

#[test]
fn task_snapshot_restores_only_the_latest_off_page_list_without_moving_cursors() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    for text in ["first", "latest"] {
        timeline.append(
            json!({"type":"todo","items":[{"text":text,"completed":false}]}),
            &options(),
        );
    }
    for index in 0..RESIDENT_ROWS + 1 {
        timeline.append(json!({"type":"user_message","text":index.to_string()}), &options());
    }
    let tail = json!({"limit":1,"includeTaskSnapshot":true});
    let expected = timeline.page(&json!({"limit":1}))?;
    let verify = |mut page: Value| {
        let snapshot = page.as_object_mut().unwrap().remove("latestTodo").unwrap();
        assert_eq!(snapshot["seqEnd"], 2);
        assert_eq!(snapshot["item"]["items"][0]["text"], "latest");
        assert_eq!(page, expected);
    };
    verify(timeline.page(&tail)?);
    timeline.persist(&path, "agent")?;
    verify(Timeline::fetch_saved(&path, "agent", &tail)?);
    let mut loaded = Timeline::load(&path, "agent")?;
    verify(loaded.page(&tail)?);
    let reset = loaded.page(&json!({"direction":"after","limit":1,"includeTaskSnapshot":true,
        "cursor":{"epoch":"stale","seq":1}}))?;
    assert_eq!(reset["reset"], true);
    assert_eq!(reset["latestTodo"]["item"]["items"][0]["text"], "latest");
    let older = json!({"direction":"before","limit":1,"includeTaskSnapshot":true});
    assert!(loaded.page(&older)?.get("latestTodo").is_none());
    loaded.append(json!({"type":"todo","items":[]}), &options());
    assert!(loaded.page(&tail)?.get("latestTodo").is_none());
    loaded.append(json!({"type":"user_message","text":"next"}), &options());
    assert_eq!(loaded.page(&tail)?["latestTodo"]["item"]["items"], json!([]));
    Ok(())
}

#[test]
fn bounded_agent_timeline_reads_older_rows_from_storage() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timeline.sqlite3");
    let mut full = Timeline::seed(&json!({"epoch":"epoch"})).unwrap();
    full.append(
        json!({"type":"user_message","text":"first target","clientMessageId":"old"}),
        &options(),
    );
    full.append(
        json!({"type":"tool_call","callId":"early","name":"read","status":"running"}),
        &options(),
    );
    for index in 0..RESIDENT_ROWS + 40 {
        full.append(
            json!({"type":"user_message","text":format!("row {index}")}),
            &options(),
        );
    }
    full.persist(&path, "agent").unwrap();
    let mut bounded = Timeline::load(&path, "agent").unwrap();
    assert_eq!(bounded.rows.len(), RESIDENT_ROWS);
    // Completing a tool row outside the resident tail updates it in place.
    let completed = json!({"type":"tool_call","callId":"early","name":"read","status":"completed"});
    full.append(completed.clone(), &options());
    bounded
        .append_persisted(&path, "agent", completed, &options())
        .unwrap();
    assert_eq!(bounded.rows.len(), RESIDENT_ROWS);
    let last = full.next_seq() - 1;
    // Hydration must not assume that the newest evicted position finished last.
    let reloaded = Timeline::load(&path, "agent").unwrap();
    let catch_up = json!({"direction":"after","cursor":{"epoch":"epoch","seq":last-1},"limit":1});
    assert_eq!(reloaded.page(&catch_up).unwrap(), full.fetch(&catch_up));
    for page in [
        json!({"limit":40}),
        json!({"limit":0}),
        json!({"direction":"before","cursor":{"epoch":"epoch","seq":last},"limit":10}),
        json!({"direction":"before","cursor":{"epoch":"epoch","seq":12},"limit":5}),
        json!({"direction":"before","cursor":{"epoch":"epoch","seq":i64::MIN},"limit":1}),
        json!({"direction":"after","cursor":{"epoch":"epoch","seq":0},"limit":3}),
        json!({"direction":"after","cursor":{"epoch":"epoch","seq":last - 5},"limit":3}),
        json!({"direction":"after","cursor":{"epoch":"epoch","seq":i64::MAX},"limit":1}),
        json!({"direction":"after","cursor":{"epoch":"stale","seq":4},"limit":2}),
    ] {
        assert_eq!(bounded.page(&page).unwrap(), full.fetch(&page), "{page}");
    }
    let distant = json!({"direction":"before","cursor":{"epoch":"epoch","seq":10},"limit":2});
    storage::take_read_counts();
    assert_eq!(bounded.page(&distant).unwrap(), full.fetch(&distant));
    assert_eq!(storage::take_read_counts(), (2, 2));
    let search = json!({"query":"target"});
    assert_eq!(
        bounded.search(&search).unwrap(),
        full.search(&search).unwrap()
    );
    assert_eq!(bounded.prompts().unwrap(), full.prompts().unwrap());
    assert_eq!(bounded.all_items().unwrap(), full.items());
    assert_eq!(
        bounded.submitted_user_message("old").unwrap().unwrap()["item"]["text"],
        "first target"
    );
    assert_eq!(bounded.last_item().unwrap().unwrap()["status"], "completed");
    assert_eq!(
        Timeline::fetch_saved(&path, "agent", &json!({"limit":0})).unwrap(),
        full.fetch(&json!({"limit":0}))
    );
}
