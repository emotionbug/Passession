use super::super::output::{self, Format};
use super::*;
use tokio_util::sync::CancellationToken;

/// `keep` stops paging once that many displayable items have been read.
pub(super) async fn history(
    client: &DaemonClient,
    context: &Context,
    id: &str,
    timeout: Duration,
    keep: Option<usize>,
) -> Result<Vec<Value>> {
    entries(client, context, id, timeout, None, None, keep).await
}
pub(super) fn transcript(items: &[Value], tail: Option<usize>) -> Result<String> {
    if tail == Some(0) {
        return Ok(String::new());
    }
    let options = tail
        .map(|max| json!({"maxItems":max}))
        .unwrap_or_else(|| json!({}));
    // The daemon has already projected these rows with their turn boundaries.
    let entries = crate::activity::curate_projected(items, &options)?;
    if entries.is_empty() {
        return Ok("No activity to display.".into());
    }
    Ok(entries
        .iter()
        .map(|e| text(e, "text"))
        .collect::<Vec<_>>()
        .join("\n"))
}
fn matches(item: &Value, filter: Option<&str>) -> bool {
    let Some(filter) = filter else { return true };
    let filter = filter.to_ascii_lowercase();
    let kind = text(item, "type").to_ascii_lowercase();
    match filter.as_str() {
        "tools" => kind == "tool_call",
        "text" => matches!(
            kind.as_str(),
            "user_message" | "assistant_message" | "reasoning"
        ),
        "errors" => kind == "error",
        "permissions" => kind.contains("permission"),
        _ => kind.contains(&filter),
    }
}
fn timestamp(raw: &str) -> Result<i64> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .map(|date| date.timestamp_millis())
        .or_else(|_| {
            chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d").map(|date| {
                date.and_hms_opt(0, 0, 0)
                    .unwrap()
                    .and_utc()
                    .timestamp_millis()
            })
        })
        .map_err(|_| {
            error(
                "INVALID_TIMESTAMP",
                format!(
                    "Invalid --since value: {raw}. Use a timestamp such as 2026-01-01T00:00:00Z."
                ),
            )
        })
}
async fn entries(
    client: &DaemonClient,
    context: &Context,
    id: &str,
    timeout: Duration,
    since: Option<i64>,
    filter: Option<&str>,
    keep: Option<usize>,
) -> Result<Vec<Value>> {
    read_pages(id, since, filter, keep, async |request| {
        client
            .request_cancellable(
                request,
                "fetch_agent_timeline_response",
                timeout,
                context.cancel.clone(),
            )
            .await
    })
    .await
}

/// Rows per request. A long session's whole history in one response can
/// exceed the host's per-client output limit, which drops the connection.
const PAGE_ROWS: usize = 200;
/// A history replaced this often while being read is reported, not chased.
const MAX_HISTORY_RESTARTS: usize = 3;

/// Reads the projected timeline newest page first, back to `since` or until
/// `keep` displayable items match, and returns their items oldest first.
async fn read_pages(
    id: &str,
    since: Option<i64>,
    filter: Option<&str>,
    keep: Option<usize>,
    mut fetch: impl AsyncFnMut(Value) -> Result<Value>,
) -> Result<Vec<Value>> {
    let tail = json!({"type":"fetch_agent_timeline_request","agentId":id,"direction":"tail","limit":PAGE_ROWS,"projection":"projected"});
    let mut request = tail.clone();
    let mut pages: Vec<Vec<Value>> = Vec::new();
    let mut epoch = Value::Null;
    let mut kept = 0;
    let mut restarts = 0;
    loop {
        let mut payload = fetch(request).await?;
        if pages.is_empty() {
            epoch = payload["epoch"].take();
        } else if payload["epoch"] != epoch {
            // Compaction or a native replay replaced the rows between pages.
            restarts += 1;
            if restarts == MAX_HISTORY_RESTARTS {
                return Err(error(
                    "TIMELINE_CHANGED",
                    "The agent's history kept changing while it was read; try again",
                ));
            }
            pages.clear();
            kept = 0;
            request = tail.clone();
            continue;
        }
        let mut entries = match payload["entries"].take() {
            Value::Array(entries) => entries,
            _ => {
                return Err(error(
                    "DAEMON_INVALID_RESPONSE",
                    "Daemon response is missing the entries array",
                ));
            }
        };
        let older = payload["hasOlder"] == true && !entries.is_empty();
        let reached_since = since.is_some_and(|since| {
            entries.first().is_some_and(|entry| {
                !timestamp(text(entry, "timestamp")).is_ok_and(|date| date >= since)
            })
        });
        entries.retain_mut(|entry| {
            if since.is_some_and(|since| {
                !timestamp(text(entry, "timestamp")).is_ok_and(|date| date >= since)
            }) || !matches(&entry["item"], filter)
            {
                return false;
            }
            *entry = entry["item"].take();
            true
        });
        kept += entries
            .iter()
            .filter(|item| !crate::activity::usage_only(item))
            .count();
        pages.push(entries);
        if !older || reached_since || keep.is_some_and(|keep| kept >= keep) {
            break;
        }
        request = json!({"type":"fetch_agent_timeline_request","agentId":id,"direction":"before","limit":PAGE_ROWS,"cursor":payload["startCursor"].take(),"projection":"projected"});
    }
    Ok(pages.into_iter().rev().flatten().collect())
}
pub(super) async fn logs(
    m: &ArgMatches,
    context: &Context,
    client: &DaemonClient,
    attach: bool,
) -> Result<Output> {
    let id = fetch(client, context, required(m, "id")?).await?;
    let id = text(&id, "id");
    if attach {
        attach_stream(client, context, id, context.cancel.clone()).await?;
        return Ok(Output::new(Value::Null).silent());
    }
    let tail = string(m, "tail")
        .map(|v| {
            v.parse::<usize>().map_err(|_| {
                error(
                    "INVALID_TAIL",
                    format!("Invalid --tail value: {v}; expected a non-negative integer"),
                )
            })
        })
        .transpose()?;
    let since = string(m, "since").map(timestamp).transpose()?;
    let filter = string(m, "filter");
    if flag(m, "follow") {
        follow(
            client,
            context,
            id,
            filter,
            since,
            tail.or(Some(10)),
            context.cancel.clone(),
        )
        .await?;
        return Ok(Output::new(Value::Null).silent());
    }
    let mut items = entries(
        client,
        context,
        id,
        Duration::from_secs(60),
        since,
        filter,
        tail,
    )
    .await?;
    let human = if context.output.format == Format::Table && !context.output.quiet {
        Some(transcript(&items, tail)?)
    } else {
        None
    };
    if let Some(tail) = tail {
        items.drain(..items.len().saturating_sub(tail));
    }
    let mut output = Output::new(Value::Array(items));
    output.human = human;
    Ok(output)
}
struct Chain {
    reasoning: bool,
    turn: Value,
    message: Value,
    stream: Value,
    trailing: String,
    emitted: bool,
    newline: bool,
}
enum View<'a> {
    Logs(Option<&'a str>),
    Attach,
}
struct Writer<'a, F> {
    view: View<'a>,
    chain: Option<Chain>,
    write: F,
}
impl<'a, F: FnMut(&str) -> Result<()>> Writer<'a, F> {
    fn new(view: View<'a>, write: F) -> Self {
        Self {
            view,
            chain: None,
            write,
        }
    }
    fn end(&mut self) -> Result<()> {
        if let Some(chain) = self.chain.take()
            && chain.emitted
            && !chain.newline
        {
            (self.write)("\n")?;
        }
        Ok(())
    }
    fn push(&mut self, item: &Value, turn: &Value) -> Result<()> {
        if let View::Logs(filter) = self.view
            && !matches(item, filter)
        {
            return self.end();
        }
        let kind = text(item, "type");
        if !matches!(kind, "assistant_message" | "reasoning") {
            self.end()?;
            if matches!(self.view, View::Attach) {
                return attached_item(item);
            }
            let rendered = transcript(std::slice::from_ref(item), None)?;
            if rendered != "No activity to display." {
                output::stdout(&rendered)?;
            }
            return Ok(());
        }
        // An accounting suffix closes the run even when the next request reuses its id.
        if crate::activity::usage_only(item) {
            return self.end();
        }
        let reasoning = kind == "reasoning";
        let stream = &item["metadata"]["ompStreamMessageId"];
        let same = self.chain.as_ref().is_some_and(|chain| {
            chain.reasoning == reasoning
                && chain.turn == *turn
                && chain.stream == *stream
                && (reasoning || item["messageId"].is_null() || chain.message == item["messageId"])
        });
        if !same {
            self.end()?;
            self.chain = Some(Chain {
                reasoning,
                turn: turn.clone(),
                message: item["messageId"].clone(),
                stream: stream.clone(),
                trailing: String::new(),
                emitted: false,
                newline: false,
            });
        }
        let chain = self.chain.as_mut().unwrap();
        let chunk = text(item, "text");
        let content = match self.view {
            View::Attach => chunk,
            View::Logs(_) if chain.emitted => chunk.trim_end(),
            View::Logs(_) => chunk.trim(),
        };
        if !content.is_empty() {
            if !chain.emitted && reasoning {
                (self.write)(match self.view {
                    View::Attach => "\n[Reasoning] ",
                    View::Logs(_) => "[Thought] ",
                })?;
            }
            if !chain.trailing.is_empty() {
                (self.write)(&chain.trailing)?;
                chain.trailing.clear();
            }
            (self.write)(content)?;
            chain.emitted = true;
            chain.newline = content.ends_with('\n');
        }
        if item.get("ompRequest").is_some() {
            return self.end();
        }
        if chain.emitted && matches!(self.view, View::Logs(_)) {
            chain.trailing.push_str(&chunk[chunk.trim_end().len()..]);
        }
        Ok(())
    }
}
pub(super) async fn follow(
    client: &DaemonClient,
    context: &Context,
    id: &str,
    filter: Option<&str>,
    since: Option<i64>,
    tail: Option<usize>,
    stop: CancellationToken,
) -> Result<()> {
    let items = entries(
        client,
        context,
        id,
        Duration::from_secs(2),
        since,
        filter,
        tail,
    )
    .await;
    match items {
        Ok(items) => {
            if context.output.format == Format::Json {
                let tail = tail.unwrap_or(items.len());
                for item in items.iter().skip(items.len().saturating_sub(tail)) {
                    output::stdout(&serde_json::to_string(item)?)?;
                }
            } else {
                let rendered = transcript(&items, tail)?;
                if !rendered.is_empty() && rendered != "No activity to display." {
                    output::stdout(&rendered)?;
                }
            }
        }
        Err(error) => eprintln!("Warning: failed to fetch existing timeline: {error}"),
    }
    let mut receiver = client.subscribe();
    let subscription = rpc(
        client,
        context,
        json!({"type":"agent.timeline.set_subscription.request","agentIds":[id]}),
        "agent.timeline.set_subscription.response",
    )
    .await?;
    let subscription_id = subscription["subscriptionId"]
        .as_str()
        .ok_or_else(|| anyhow!("Host did not assign timeline subscription ownership"))?;
    let mut writer = Writer::new(View::Logs(filter), output::stdout_chunk);
    let result:Result<()>=async{
        if context.output.format!=Format::Json{
            let count=tail.unwrap_or(10);let label=if count==0{"no history".into()}else{format!("last {count} entr{}",if count==1{"y"}else{"ies"})};
            output::stdout(&format!("\n--- Following logs ({label}; Ctrl+C to stop) ---\n"))?;
        }
        loop{let event=tokio::select!{biased;_=stop.cancelled()=>break,_=context.cancel.cancelled()=>break,event=receiver.recv()=>event?};
        if event["payload"]["subscriptionId"]!=subscription_id{continue;}
        if event["type"]=="subscription.error"{return Err(anyhow!("Timeline observation stopped: {}",event["payload"]["error"].as_str().unwrap_or("Subscription closed")));}
        if event["type"]=="agent.timeline.replacement"{writer.end()?;if context.output.format==Format::Json{output::stdout(&serde_json::to_string(&event)?)?;}else{output::stdout("\n[Timeline replaced; earlier output is no longer current]")?;}continue;}
        if event["type"]!="agent_stream"||event["payload"]["agentId"]!=id{continue;}let update=&event["payload"]["event"];
        if update["type"]=="timeline"{if since.is_some_and(|since|!timestamp(text(&event["payload"],"timestamp")).is_ok_and(|date|date>=since)){continue;}
            if context.output.format==Format::Json{if matches(&update["item"],filter){output::stdout(&serde_json::to_string(&update["item"])?)?;}}else{writer.push(&update["item"],&update["turnId"])?;}
        }else if matches!(text(update,"type"),"turn_completed"|"turn_failed"|"turn_canceled"){
            writer.end()?;
            if context.output.format != Format::Json {
                if update["type"] == "turn_canceled" && filter.is_none() {
                    eprintln!("[Turn Canceled] {}", text(update,"reason"));
                } else if update["type"] == "turn_failed" && filter.is_some_and(|f| f.eq_ignore_ascii_case("errors")) {
                    eprintln!("[Turn Failed] {}", text(update,"error"));
                }
            }
        }
    }Ok(())}.await;
    let flush = writer.end();
    let released = client.release_subscription(subscription_id).await;
    if context.cancel.is_cancelled() {
        return Ok(());
    }
    result?;
    flush?;
    released?;
    Ok(())
}
fn attached_item(item: &Value) -> Result<()> {
    match text(item, "type") {
        "tool_call" => output::stdout(&format!(
            "\n[Tool: {}] {}",
            text(item, "name"),
            item["status"].as_str().unwrap_or("started")
        ))?,
        "todo" => output::stdout(&format!(
            "\n[Todo] {}/{} completed",
            array(&item["items"])
                .iter()
                .filter(|i| i["completed"] == true)
                .count(),
            array(&item["items"]).len()
        ))?,
        "error" => eprintln!("\n[Error] {}", text(item, "message")),
        "user_message" => output::stdout(&format!("\n[User] {}", text(item, "text")))?,
        _ => {}
    }
    Ok(())
}
pub(super) async fn attach_stream(
    client: &DaemonClient,
    context: &Context,
    id: &str,
    stop: CancellationToken,
) -> Result<()> {
    let structured = context.output.format == Format::Json;
    if !structured {
        output::stdout(&format!(
            "Fetching history for agent {}...\n(Press Ctrl+C to detach)\n",
            short(id)
        ))?;
    }
    let mut writer = Writer::new(View::Attach, output::stdout_chunk);
    match history(client, context, id, Duration::from_secs(2), None).await {
        Ok(items) => {
            for item in items {
                if structured {
                    output::stdout(&serde_json::to_string(&item)?)?;
                } else {
                    writer.push(&item, &Value::Null)?;
                    writer.end()?;
                }
            }
        }
        Err(error) => eprintln!("Warning: failed to fetch existing timeline: {error}"),
    }
    let mut receiver = client.subscribe();
    let owned = rpc(
        client,
        context,
        json!({"type":"agent.timeline.set_subscription.request","agentIds":[id]}),
        "agent.timeline.set_subscription.response",
    )
    .await?;
    let ownership = owned["subscriptionId"]
        .as_str()
        .ok_or_else(|| anyhow!("Host did not assign timeline ownership"))?;
    let result:Result<()>=async{
        if !structured{output::stdout(&format!("Attached to agent {}.",short(id)))?;}
        loop{
            let message=tokio::select!{_=stop.cancelled()=>break,_=context.cancel.cancelled()=>break,message=receiver.recv()=>message?};
            if message["payload"]["subscriptionId"]!=ownership{continue;}
            if structured{output::stdout(&serde_json::to_string(&message)?)?;}
            if message["type"]=="subscription.error"{return Err(anyhow!("Timeline observation stopped: {}",text(&message["payload"],"error")));}
            if structured{continue;}
            if message["type"]=="agent.timeline.replacement"{writer.end()?;output::stdout("\n[Timeline replaced; earlier output is no longer current]")?;continue;}
            if message["type"]!="agent_stream"{continue;}
            let event=&message["payload"]["event"];
            if event["type"]=="timeline" {
                writer.push(&event["item"], &event["turnId"])?;
                continue;
            }
            writer.end()?;
            match text(event,"type"){
                "permission_requested"=>{output::stdout(&format!("\n[Permission Required] {}",text(&event["request"],"name")))?;if let Some(description)=event["request"]["description"].as_str(){output::stdout(&format!("  {description}"))?;}},
                "permission_resolved"=>output::stdout(&format!("\n[Permission {}]",text(&event["resolution"],"behavior")))?,
                "turn_failed"=>eprintln!("\n[Turn Failed] {}",text(event,"error")),
                "turn_canceled"=>eprintln!("\n[Turn Canceled] {}",text(event,"reason")),
                "attention_required"=>output::stdout(&format!("\n[Attention Required: {}]",text(event,"reason")))?,
                _=>{}
            }
        }Ok(())
    }.await;
    let released = client.release_subscription(ownership).await;
    if !structured {
        writer.end()?;
        output::stdout("\n\nDetaching from agent...")?;
    }
    if context.cancel.is_cancelled() {
        return Ok(());
    }
    result?;
    released?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filters_include_reasoning_and_unknown_event_substrings() {
        assert!(matches(&json!({"type":"reasoning"}), Some("text")));
        assert!(!matches(&json!({"type":"tool_call"}), Some("permissions")));
        assert!(matches(
            &json!({"type":"permission_requested"}),
            Some("permissions")
        ));
    }
    #[test]
    fn tail_zero_has_no_activity_sentinel() {
        assert_eq!(transcript(&[], Some(0)).unwrap(), "");
    }
    #[test]
    fn projected_logs_keep_independent_answers_across_filtered_boundaries() {
        let items = [
            json!({"type":"assistant_message","text":"first"}),
            json!({"type":"assistant_message","text":"second"}),
            json!({"type":"reasoning","ompRequest":{"totalTokens":3}}),
        ];
        assert_eq!(transcript(&items, None).unwrap(), "first\nsecond");
        assert_eq!(transcript(&items, Some(1)).unwrap(), "second");
    }
    #[test]
    fn omp_request_boundaries_survive_reused_and_missing_ids_in_live_output() {
        for view in [View::Logs(None), View::Attach] {
            let mut rendered = String::new();
            let mut writer = Writer::new(view, |chunk: &str| {
                rendered.push_str(chunk);
                Ok(())
            });
            let turn = json!("t");
            for item in [
                json!({"type":"assistant_message","messageId":"m","text":"first "}),
                json!({"type":"assistant_message","messageId":"m","text":"answer"}),
                json!({"type":"assistant_message","messageId":"m","text":" \n","ompRequest":{}}),
                json!({"type":"assistant_message","messageId":"m","text":"second","ompRequest":{}}),
                json!({"type":"assistant_message","text":"third","ompRequest":{}}),
                json!({"type":"assistant_message","text":"fourth"}),
                json!({"type":"reasoning","ompRequest":{}}),
            ] {
                writer.push(&item, &turn).unwrap();
            }
            writer.end().unwrap();
            assert_eq!(rendered, "first answer\nsecond\nthird\nfourth\n");
        }
    }
    #[test]
    fn reasoning_uses_native_message_and_turn_boundaries() {
        let mut rendered = String::new();
        let mut writer = Writer::new(View::Logs(None), |chunk: &str| {
            rendered.push_str(chunk);
            Ok(())
        });
        for (turn, id, chunk) in [
            ("a", "1", " one "),
            ("a", "1", "two"),
            ("a", "2", "three"),
            ("b", "2", "four"),
        ] {
            writer
                .push(
                    &json!({"type":"reasoning","text":chunk,"metadata":{"ompStreamMessageId":id}}),
                    &json!(turn),
                )
                .unwrap();
        }
        writer.end().unwrap();
        assert_eq!(
            rendered,
            "[Thought] one two\n[Thought] three\n[Thought] four\n"
        );
    }
    /// Serves `rows` like the host: newest page for `tail`, older ones by cursor.
    fn pages(rows: &[Value], epochs: &mut impl FnMut() -> &'static str, request: &Value) -> Value {
        let limit = request["limit"].as_u64().unwrap() as usize;
        let end = match request["direction"].as_str().unwrap() {
            "tail" => rows.len(),
            "before" => request["cursor"].as_u64().unwrap() as usize,
            other => panic!("unexpected direction {other}"),
        };
        let start = end.saturating_sub(limit);
        json!({"epoch":epochs(),"entries":rows[start..end],"hasOlder":start > 0,"startCursor":start})
    }

    fn rows(count: usize) -> Vec<Value> {
        (0..count)
            .map(|i| {
                let item = if i % 3 == 2 {
                    json!({"type":"reasoning","ompRequest":{"totalTokens":1}})
                } else {
                    json!({"type":"assistant_message","text":format!("row {i}")})
                };
                json!({"timestamp":format!("2026-01-01T00:{:02}:{:02}Z", i / 60, i % 60),"item":item})
            })
            .collect()
    }

    #[tokio::test]
    async fn logs_page_back_only_as_far_as_the_tail_or_since_needs() {
        let all = rows(PAGE_ROWS * 3 + 17);
        let mut requests = 0;
        let read = async |since, keep, requests: &mut usize| {
            read_pages("a", since, None, keep, async |request| {
                *requests += 1;
                Ok(pages(&all, &mut || "e", &request))
            })
            .await
            .unwrap()
        };
        let tail = read(None, Some(PAGE_ROWS + 5), &mut requests).await;
        assert_eq!(requests, 2, "usage-only rows do not count toward the tail");
        assert_eq!(tail.last(), all.last().map(|row| &row["item"]));
        let shown = transcript(&tail, Some(PAGE_ROWS + 5)).unwrap();
        assert_eq!(shown.lines().count(), PAGE_ROWS + 5);
        assert_eq!(
            shown.lines().last(),
            Some(format!("row {}", all.len() - 1).as_str())
        );

        requests = 0;
        let everything = read(None, None, &mut requests).await;
        assert_eq!(requests, 4);
        assert_eq!(everything.len(), all.len());
        assert!(
            everything
                .iter()
                .zip(&all)
                .all(|(item, row)| *item == row["item"])
        );

        requests = 0;
        let since = timestamp("2026-01-01T00:10:00Z").unwrap();
        let recent = read(Some(since), None, &mut requests).await;
        assert_eq!(requests, 1);
        assert_eq!(recent.len(), all.len() - 600);
    }

    #[tokio::test]
    async fn logs_restart_when_history_is_replaced_between_pages() {
        let all = rows(PAGE_ROWS * 2);
        let epochs = ["old", "new", "new", "new"];
        let mut served = 0;
        let read = read_pages("a", None, None, None, async |request| {
            let mut next = || {
                served += 1;
                epochs[served - 1]
            };
            Ok(pages(&all, &mut next, &request))
        })
        .await
        .unwrap();
        assert_eq!(
            served, 4,
            "the replaced history is read again from its tail"
        );
        assert_eq!(read.len(), all.len());

        let mut flips = ["a", "b"].into_iter().cycle();
        let error = read_pages("a", None, None, None, async |request| {
            Ok(pages(&all, &mut || flips.next().unwrap(), &request))
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("kept changing"), "{error}");
    }

    #[test]
    fn since_accepts_date_or_rfc3339() {
        assert_eq!(
            timestamp("2026-01-01").unwrap(),
            timestamp("2026-01-01T00:00:00Z").unwrap()
        );
        assert!(timestamp("yesterdayish").is_err());
    }
}
