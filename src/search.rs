//! Slack's message search, `search.messages`: what a query finds in the
//! conversations you can see, newest first, one page. The query is
//! Slack's own, operators included (`in:#dev from:@jane before:2026-10-01`).

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::Value;

use crate::api::{self, Client};
use crate::history::{Message, layout_text, message_from};
use crate::names::Names;
use crate::target::parse_permalink;
use crate::view;

const METHOD: &str = "search.messages";
/// Slack's cap on a page.
pub const MAX_COUNT: usize = 100;

#[derive(Debug, Clone, Serialize)]
pub struct Found {
    /// Every match Slack counts, beyond the page too.
    pub total: u64,
    pub hits: Vec<Hit>,
}

/// One message the query found, where it was posted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hit {
    pub channel: String,
    /// Its `thread_ts` comes from the permalink: a search match carries
    /// none of its own. An app's message, which a match carries without
    /// its text, takes it from its blocks and attachments (`layout_text`).
    #[serde(flatten)]
    pub message: Message,
    pub permalink: String,
}

pub fn fetch(client: &Client, query: &str, count: usize) -> Result<Found, api::Error> {
    let count = count.clamp(1, MAX_COUNT).to_string();
    let body = client.call(
        METHOD,
        &[
            ("query", query),
            ("count", &count),
            ("sort", "timestamp"),
            ("sort_dir", "desc"),
        ],
    )?;
    parse(&body)
}

/// Name what the hits show: their conversations, the person of a direct
/// message, the authors, the people mentioned and the channels linked.
pub fn name(client: &Client, names: &mut Names, hits: &[Hit]) -> Result<(), api::Error> {
    let mut people = BTreeSet::new();
    let mut places: BTreeSet<String> = hits.iter().map(|hit| hit.channel.clone()).collect();
    for hit in hits {
        view::collect_names(&mut people, &mut places, &hit.message);
    }
    names.resolve_channels(client, places)?;
    people.extend(
        hits.iter()
            .filter_map(|hit| names.channel(&hit.channel)?.user.clone()),
    );
    names.resolve_users(client, people)
}

pub fn parse(body: &Value) -> Result<Found, api::Error> {
    let block = body.get("messages").ok_or_else(|| api::Error::Shape {
        method: METHOD.to_string(),
        reason: "no `messages` block".to_string(),
    })?;
    let total = block.get("total").and_then(Value::as_u64).unwrap_or(0);
    let matches = block.get("matches").and_then(Value::as_array);
    let hits: Vec<Hit> = matches
        .map(|matches| matches.iter().filter_map(hit_from).collect())
        .unwrap_or_default();
    // Slack found something and none of it reads: a shape that moved,
    // which "nothing matches" would hide.
    let broken = match matches {
        None if total > 0 => Some(format!("{total} matches and no `matches` list")),
        Some(matches) if hits.is_empty() && !matches.is_empty() => {
            Some(format!("{} matches, none readable", matches.len()))
        }
        _ => None,
    };
    if let Some(reason) = broken {
        return Err(api::Error::Shape {
            method: METHOD.to_string(),
            reason,
        });
    }
    Ok(Found { total, hits })
}

fn hit_from(raw: &Value) -> Option<Hit> {
    let channel = raw.pointer("/channel/id").and_then(Value::as_str)?;
    let permalink = raw.get("permalink").and_then(Value::as_str)?;
    let mut message = message_from(raw)?;
    if message.text.is_empty() {
        message.text = layout_text(raw);
        message
            .attachments
            .retain(|title| !message.text.contains(title.as_str()));
    }
    message.thread_ts = parse_permalink(permalink).and_then(|link| link.thread_ts);
    Some(Hit {
        channel: channel.to_string(),
        message,
        permalink: permalink.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_match_keeps_its_channel_its_permalink_and_its_thread() {
        let body = json!({
            "ok": true,
            "messages": {
                "total": 1801,
                "matches": [
                    {"type": "message", "ts": "1700000030.000200", "user": "U1", "text": "a reply about deploy",
                     "channel": {"id": "C0A754E2V", "name": "dev"},
                     "permalink": "https://acme.slack.com/archives/C0A754E2V/p1700000030000200?thread_ts=1700000010.000100&cid=C0A754E2V"},
                    {"type": "im", "ts": "1700000020.000100", "user": "U2", "text": "deploy?",
                     "channel": {"id": "D06JANE12", "name": "U2", "is_im": true},
                     "permalink": "https://acme.slack.com/archives/D06JANE12/p1700000020000100"},
                    {"type": "message", "ts": "1700000015.000100", "text": "no channel",
                     "permalink": "https://acme.slack.com/archives/C0A754E2V/p1700000015000100"},
                ]
            }
        });
        let found = parse(&body).unwrap();
        assert_eq!(found.total, 1801);
        assert_eq!(found.hits.len(), 2, "a match without a channel is dropped");
        let reply = &found.hits[0];
        assert_eq!(reply.channel, "C0A754E2V");
        assert!(reply.message.is_reply());
        assert_eq!(
            reply.message.thread_ts.as_deref(),
            Some("1700000010.000100")
        );
        let dm = &found.hits[1];
        assert_eq!(dm.channel, "D06JANE12");
        assert!(dm.message.thread_ts.is_none());
    }

    #[test]
    fn an_apps_match_reads_its_blocks_and_attachments() {
        let body: Value =
            serde_json::from_str(include_str!("../tests/fixtures/search_messages.json")).unwrap();
        let found = parse(&body).unwrap();
        let hit = |ts: &str| {
            found
                .hits
                .iter()
                .find(|hit| hit.message.ts == ts)
                .unwrap_or_else(|| panic!("no match {ts}"))
                .message
                .clone()
        };

        let alert = hit("1796140533.106639");
        assert_eq!(
            alert.text,
            ":large_green_circle: *<https://acme.pagerduty.com/incidents/Q0EXAMPLE01|[FIRING] checkout 5xx answers >*\n\
             :tornado: *Urgency:* High\n:globe_with_meridians: *Service:* <https://acme.pagerduty.com/services/P0SHOP1|Shop>",
            "the sections, not the buttons"
        );
        assert_eq!(alert.bot.as_deref(), Some("pagerduty eu"));

        let release = hit("1796055465.867189");
        assert_eq!(
            release.text,
            "New release published by <https://github.com/apps/github-actions|github-actions[bot]>\n\
             <https://github.com/acme/shop/releases/tag/checkout/v1.6.0|Release - checkout 1.6.0>\n\
             *Added*\n\n• Rate-limit the payment routes (<https://github.com/acme/shop/pull/4397|#4397>)",
            "pretext, title and text, not the fallback nor the footer"
        );
        assert!(
            release.attachments.is_empty(),
            "a title the text says is not listed again"
        );

        let workflow = hit("1796050583.326739");
        assert_eq!(
            workflow.text,
            "Workflow was triggered via schedule by <https://github.com/jane|jane>\n\
             <https://github.com/acme/shop/actions/runs/4655/attempts/1| nightly #2792>\n\
             *Status*: :x: Failure\n*Reviewers*: <@U0JANE001>",
            "fields as title and value, an empty one dropped"
        );
        assert!(workflow.mentions("U0JANE001"));

        let jira = hit("1796141038.002200");
        assert_eq!(
            jira.text,
            "*Sam moved a Bug you are assigned to from `To Do` ⟶ `In Progress`*\n\
             *<https://acme.atlassian.net/browse/SHOP-31?atlOrigin=x&amp;j=1|SHOP-31 Cart total skips the discount>*\n\
             Status: *In Progress*  Type: *Bug*",
            "a context on one line, without its images or the section's menu"
        );

        let status = hit("1796058360.100100");
        assert_eq!(
            status.text,
            "Shop status &lt;internal&gt; &amp; partners\n\
             Shop status · Scheduled maintenance\n\
             *Payment gateway update*\n*Impact:* a few seconds of errors\nIngestion: unaffected\n\
             Subscribe to updates",
            "plain text escaped, an attachment's blocks, a fallback when nothing else reads"
        );

        let person = hit("1796142000.000100");
        assert_eq!(person.text, "looking at the checkout alert");
        assert_eq!(
            person.attachments,
            ["Runbook: checkout"],
            "a message with a text keeps it and its attachments"
        );
    }

    #[test]
    fn no_match_is_an_empty_page_and_no_block_a_shape_error() {
        let found = parse(&json!({"ok": true, "messages": {"total": 0}})).unwrap();
        assert!(found.hits.is_empty());
        assert!(matches!(
            parse(&json!({"ok": true})),
            Err(api::Error::Shape { .. })
        ));
    }

    #[test]
    fn matches_that_none_reads_are_a_shape_error() {
        let moved = json!({"ok": true, "messages": {"total": 3, "matches": [
            {"ts": "1.0", "text": "a", "channel": "C1", "permalink": "https://acme.slack.com/archives/C1/p1"}
        ]}});
        assert!(matches!(parse(&moved), Err(api::Error::Shape { .. })));
        let gone = json!({"ok": true, "messages": {"total": 3}});
        assert!(matches!(parse(&gone), Err(api::Error::Shape { .. })));
    }
}
