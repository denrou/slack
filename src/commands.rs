//! The glue between the command line and the modules: one function per
//! command, each returning an error the main function prints.

use std::collections::{BTreeSet, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::api::{self, Client, Credentials, Identity};
use crate::auth::chrome::{self, ClearOutcome};
use crate::auth::{capture, cdp};
use crate::counts::Kind;
use crate::directory::Listed;
use crate::names::Names;
use crate::presence::{self, Described, Person, Presence};
use crate::store::{Workspace, Workspaces};
use crate::style::Style;
use crate::target::parse_permalink;
use crate::view::{MessageList, Refs, Scope};
use crate::{
    about, counts, directory, download, drafts, history, lastview, mrkdwn, par, react, read,
    replies, search, send, status, target, upload, view, when,
};

pub fn unreads(json: bool, no_color: bool) -> Result<()> {
    let store = Workspaces::load()?;
    let (team_id, workspace) = store.default_workspace()?;
    let client = workspace.client();
    let mut names = Names::load();
    let counts = counts::fetch(&client)?;
    let view = view::build(&client, &counts, &mut names)?;
    names.save();
    if let Err(err) = lastview::remember(team_id, &view) {
        crate::warn::warn(format!(
            "could not record the view for `slack read`: {err:#}"
        ));
    }
    if json {
        print_json(&view)?;
        return Ok(());
    }
    let style = Style::detect(no_color);
    to_stdout(|out| view::render(&view, &names, &style, workspace.user_id.as_deref(), out))
}

/// Print through a locked stdout. `slack | head` closes the pipe early;
/// that is not an error.
fn to_stdout(print: impl FnOnce(&mut dyn Write) -> io::Result<()>) -> Result<()> {
    let stdout = io::stdout();
    match print(&mut stdout.lock()) {
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => Ok(other?),
    }
}

/// Pretty JSON to stdout; a reader that stops early is not an error.
fn print_json(value: &impl serde::Serialize) -> Result<()> {
    to_stdout(|out| {
        serde_json::to_writer_pretty(&mut *out, value).map_err(io::Error::other)?;
        writeln!(out)
    })
}

pub fn count(json: bool) -> Result<()> {
    let store = Workspaces::load()?;
    let (_, workspace) = store.default_workspace()?;
    let counts = counts::fetch(&workspace.client())?;
    if json {
        return print_json(&json!({
            "unread": counts.unread_count(),
            "me": counts.me_count(),
        }));
    }
    println!("{}", counts.unread_count());
    Ok(())
}

pub fn send(
    target: &str,
    text: Option<&str>,
    thread: Option<&str>,
    at: Option<&str>,
    draft: bool,
    files: &[PathBuf],
) -> Result<()> {
    // Before anything is read: a wrong time or a wrong path fails without
    // a lookup.
    let delivery = match at {
        Some(spec) => send::Delivery::At(when::parse(spec, &jiff::Zoned::now())?),
        None if draft => send::Delivery::Draft,
        None => send::Delivery::Now,
    };
    let files = upload::check(files)?;
    let store = Workspaces::load()?;
    let (team_id, workspace) = store.default_workspace()?;
    let mut names = Names::load();
    let request = send::Request {
        target,
        text,
        thread,
        delivery,
        files: &files,
    };
    let result = send::run(&workspace.client(), &mut names, team_id, &request);
    names.save();
    result
}

pub fn react(message: &str, emoji: &str, ts: Option<&str>, remove: bool) -> Result<()> {
    let store = Workspaces::load()?;
    let (team_id, workspace) = store.default_workspace()?;
    let mut names = Names::load();
    let result = react::run(
        &workspace.client(),
        &mut names,
        team_id,
        message,
        emoji,
        ts,
        remove,
    );
    names.save();
    result
}

/// Shows your status, sets it or clears it. With `if_unset`, a status
/// already set is left alone, so a job run every evening never replaces
/// one set by hand, for days off.
pub fn status(
    text: &str,
    emoji: Option<&str>,
    until: Option<&str>,
    clear: bool,
    if_unset: bool,
    json: bool,
) -> Result<()> {
    let store = Workspaces::load()?;
    let (_, workspace) = store.default_workspace()?;
    let client = workspace.client();
    let now = jiff::Zoned::now();
    let seconds = now.timestamp().as_second();
    if clear {
        status::clear(&client)?;
        println!("Status cleared");
        return Ok(());
    }
    let text = text.trim();
    let emoji = emoji.map(crate::emoji::name_of).unwrap_or_default();
    if text.chars().count() > status::MAX_TEXT {
        bail!(
            "a status is {} characters at most, this one has {}",
            status::MAX_TEXT,
            text.chars().count()
        );
    }
    if text.is_empty() && emoji.is_empty() {
        if until.is_some() || if_unset {
            bail!("which status? give its text, its emoji (--emoji) or both");
        }
        match status::get(&client, seconds)? {
            current if json => print_json(&current)?,
            Some(current) => println!("{}", current.describe(&now)),
            None => println!("No status"),
        }
        return Ok(());
    }
    let expires = until
        .map(|spec| when::parse(spec, &now))
        .transpose()?
        .map(|at| at.timestamp().as_second());
    if if_unset && let Some(current) = status::get(&client, seconds)? {
        println!("Kept your status: {}", current.describe(&now));
        return Ok(());
    }
    // What Slack stored, which is what the workspace sees; what was asked
    // when its answer carries no profile.
    let set = status::set(&client, text, &emoji, expires)?.unwrap_or(presence::Status {
        emoji,
        unicode: None,
        text: text.to_string(),
        expires,
    });
    println!("Status set: {}", set.describe(&now));
    Ok(())
}

pub fn download(message: &str, ts: Option<&str>, dir: &Path) -> Result<()> {
    let store = Workspaces::load()?;
    let (team_id, workspace) = store.default_workspace()?;
    let mut names = Names::load();
    let result = download::run(&workspace.client(), &mut names, team_id, message, ts, dir);
    names.save();
    result
}

pub fn thread(spec: &str, json: bool, no_color: bool) -> Result<()> {
    let store = Workspaces::load()?;
    let (team_id, workspace) = store.default_workspace()?;
    let client = workspace.client();
    let mut names = Names::load();
    let (channel, thread_ts) = thread_target(team_id, spec)?;
    let fetched = replies::fetch(&client, &channel, &thread_ts)?;
    let mut people = BTreeSet::new();
    let mut places = BTreeSet::from([channel.clone()]);
    for message in std::iter::once(&fetched.root).chain(&fetched.replies) {
        view::collect_names(&mut people, &mut places, message);
    }
    names.resolve_channels(&client, places)?;
    names.resolve_users(&client, people)?;
    names.save();

    if json {
        let value = json!({
            "channel": channel,
            "thread_ts": thread_ts,
            "root": fetched.root,
            "replies": fetched.replies,
            "has_more": fetched.has_more,
        });
        print_json(&value)?;
        return Ok(());
    }
    let style = Style::detect(no_color);
    let user = |id: &str| names.user_name(id);
    let chan = |id: &str| names.channel_name(id);
    let root = mrkdwn::render(&fetched.root.text, &user, &chan, &Style::plain());
    let count = match fetched.replies.len() {
        1 => "1 reply".to_string(),
        n => format!("{n}{} replies", if fetched.has_more { "+" } else { "" }),
    };
    println!(
        "{} › {}  {}",
        style.bold(&names.channel_label(&channel)),
        view::excerpt(&root, 60),
        style.dim(&format!("({count})"))
    );
    let mut messages = vec![fetched.root];
    messages.extend(fetched.replies);
    let list = MessageList {
        messages: &messages,
        channel: &channel,
        has_more: fetched.has_more,
        show_author: true,
        scope: Scope::Thread,
        unread_from: None,
    };
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let now = jiff::Zoned::now();
    let me = workspace.user_id.as_deref();
    view::render_messages(&list, &Refs::none(), &names, &style, me, &now, &mut out)?;
    let reference = if spec.chars().all(|c| c.is_ascii_digit()) {
        spec.to_string()
    } else {
        target::permalink(&workspace.url, &channel, &thread_ts, None)
    };
    writeln!(
        out,
        "{}",
        style.dim(&format!("reply with: slack send {reference} \"…\""))
    )?;
    Ok(())
}

/// A thread number from the last view, or a permalink to any message of
/// the thread.
fn thread_target(team_id: &str, spec: &str) -> Result<(String, String)> {
    if !spec.is_empty() && spec.chars().all(|c| c.is_ascii_digit()) {
        let number: usize = spec.parse().context("not a thread number")?;
        let thread = lastview::thread_ref(team_id, number)?.ok_or_else(|| {
            anyhow::anyhow!("the last view numbered no thread {number}; run `slack unreads` first")
        })?;
        return Ok((thread.channel, thread.ts));
    }
    if let Some(link) = parse_permalink(spec) {
        let thread_ts = link.thread();
        return Ok((link.channel, thread_ts));
    }
    bail!(
        "`{spec}` is neither a thread number from the last `slack unreads` output nor a Slack \
         permalink"
    )
}

pub fn channels(filter: &str, json: bool) -> Result<()> {
    let store = Workspaces::load()?;
    let (_, workspace) = store.default_workspace()?;
    let mut names = Names::load();
    let listed = directory::conversations(&workspace.client(), &mut names);
    names.save();
    let listed: Vec<Listed> = listed?
        .into_iter()
        .filter(|c| c.kind != Kind::Im && directory::matches(filter, &c.name))
        .collect();
    if json {
        print_json(&listed)?;
        return Ok(());
    }
    if listed.is_empty() {
        if filter.is_empty() {
            println!("You are in no channel.");
        } else {
            println!("No channel matches `{filter}`.");
        }
        return Ok(());
    }
    let style = Style::detect(false);
    let (channels, groups): (Vec<&Listed>, Vec<&Listed>) =
        listed.iter().partition(|c| c.kind == Kind::Channel);
    to_stdout(|out| {
        let mut printed = false;
        for (title, entries) in [("Channels", channels), ("Group messages", groups)] {
            if entries.is_empty() {
                continue;
            }
            if printed {
                writeln!(out)?;
            }
            printed = true;
            writeln!(out, "{}", style.heading(title))?;
            for listed in entries {
                let notes = listed.notes();
                let notes = if notes.is_empty() {
                    String::new()
                } else {
                    format!("  {}", style.dim(&format!("({})", notes.join(", "))))
                };
                writeln!(out, "  {}{notes}", style.bold(&listed.name))?;
            }
        }
        Ok(())
    })
}

pub fn people(filter: &str, json: bool) -> Result<()> {
    let store = Workspaces::load()?;
    let (_, workspace) = store.default_workspace()?;
    let client = workspace.client();
    let mut names = Names::load();
    let people = if filter.is_empty() {
        directory::correspondents(&client, &mut names)
    } else {
        directory::people(&client, &mut names, filter)
    };
    names.save();
    let people = people?;
    if json {
        print_json(&people)?;
        return Ok(());
    }
    if people.is_empty() {
        if filter.is_empty() {
            println!("No direct message yet; `slack people <name>` searches the workspace.");
        } else {
            println!("No one matches `{filter}`.");
        }
        return Ok(());
    }
    let style = Style::detect(false);
    let width = people
        .iter()
        .map(|p| p.display.chars().count() + 1)
        .max()
        .unwrap_or(0);
    to_stdout(|out| {
        for person in &people {
            let label = format!("@{}", person.display);
            let padding = " ".repeat(width - label.chars().count());
            let mut rest = Vec::new();
            if person.handle != person.display {
                rest.push(style.dim(&format!("@{}", person.handle)));
            }
            if !person.real.is_empty() && person.real != person.display {
                rest.push(person.real.clone());
            }
            if !person.title.is_empty() {
                rest.push(style.dim(&person.title));
            }
            writeln!(
                out,
                "  {}{padding}  {}",
                style.bold(&label),
                rest.join("  ")
            )?;
        }
        Ok(())
    })
}

/// The most members of a channel read for it, bots and you among them.
const WHO_MEMBERS: usize = 100;
/// The people of the DMs visited last that a bare `slack who` describes.
const WHO_RECENT: usize = 8;

pub fn who(targets: &[String], json: bool) -> Result<()> {
    let store = Workspaces::load()?;
    let (_, workspace) = store.default_workspace()?;
    let client = workspace.client();
    let me = workspace.user_id.as_deref();
    let mut names = Names::load();
    let found = who_people(&client, &mut names, targets, me).and_then(|users| {
        names.resolve_users(&client, users.clone())?;
        let people = presence::people(&client, &users)?;
        Ok((users, people))
    });
    names.save();
    let (users, mut people) = found?;
    let mut described: Vec<(directory::Person, Person)> = users
        .iter()
        .map(|id| {
            let listed = directory::Person::of(id, &names);
            (listed, people.remove(id).unwrap_or_default())
        })
        .collect();
    // Who is around first.
    described.sort_by_cached_key(|(listed, person)| {
        (
            person.presence != Some(Presence::Active),
            listed.display.to_lowercase(),
        )
    });
    let now = jiff::Zoned::now();
    if json {
        let value: Vec<Described> = described
            .iter()
            .map(|(listed, person)| {
                person.described(&listed.id, &listed.handle, &listed.display, &now)
            })
            .collect();
        return print_json(&value);
    }
    if described.is_empty() {
        if targets.is_empty() {
            println!("No direct message visited lately; name the people: slack who @jane '#team'");
        } else {
            println!("No one to describe: bots and you are left out.");
        }
        return Ok(());
    }
    let style = Style::detect(false);
    let width = described
        .iter()
        .map(|(listed, _)| listed.display.chars().count() + 1)
        .max()
        .unwrap_or(0);
    to_stdout(|out| {
        for (listed, person) in &described {
            let label = format!("@{}", listed.display);
            let padding = " ".repeat(width - label.chars().count());
            let (dot, notes) = around(person, &style, &now);
            writeln!(out, "{dot} {}{padding}  {notes}", style.bold(&label))?;
        }
        Ok(())
    })
}

/// The presence as a dot, and what follows it: the presence in words,
/// the status, their clock, the pause.
fn around(person: &Person, style: &Style, now: &jiff::Zoned) -> (&'static str, String) {
    let (dot, word) = match person.presence {
        Some(Presence::Active) => ("●", "active"),
        Some(Presence::Away) => ("○", "away"),
        None => ("?", "presence unknown"),
    };
    let mut notes = vec![style.dim(word)];
    notes.extend(person.notes(now));
    if person.profile.is_none() {
        notes.push(style.dim("status could not be read"));
    }
    (dot, notes.join(" · "))
}

pub fn about(targets: &[String], json: bool, no_color: bool) -> Result<()> {
    // Before any call: a file that does not read is the first thing to fix.
    let notes = about::Notes::load(&about::Notes::path()?)?;
    let store = Workspaces::load()?;
    let (_, workspace) = store.default_workspace()?;
    let client = workspace.client();
    let now = jiff::Zoned::now();
    let mut names = Names::load();
    let found = about_people(&client, &mut names, targets).and_then(|users| {
        names.resolve_users(&client, users.clone())?;
        // An id in place of the handle would search for nothing and read
        // as "no direct message".
        let handles = users
            .iter()
            .map(|id| {
                names
                    .user(id)
                    .map(|user| user.name.clone())
                    .ok_or_else(|| anyhow!("could not read the handle of {id}"))
            })
            .collect::<Result<Vec<String>>>()?;
        let (people, dms) = std::thread::scope(|scope| {
            let people = scope.spawn(|| presence::people(&client, &users));
            let dms = par::map(handles, |handle| about::dm(&client, &handle, &now));
            // A panic in the presence thread is a bug, not a condition to handle.
            (people.join().expect("the presence thread panicked"), dms)
        });
        let dms = dms.into_iter().collect::<Result<Vec<_>, _>>()?;
        let mut mentioned = BTreeSet::new();
        let mut places = BTreeSet::new();
        for message in dms.iter().flat_map(|dm| &dm.latest) {
            view::collect_names(&mut mentioned, &mut places, message);
        }
        names.resolve_users(&client, mentioned)?;
        names.resolve_channels(&client, places)?;
        Ok((users, people?, dms))
    });
    names.save();
    let (users, mut people, dms) = found?;
    let cards: Vec<(directory::Person, Person, about::Dm)> = users
        .iter()
        .zip(dms)
        .map(|(id, dm)| {
            let listed = directory::Person::of(id, &names);
            (listed, people.remove(id).unwrap_or_default(), dm)
        })
        .collect();
    // Read fresh with the profile, since the name cache keeps a title for
    // good; the cached one only when the profile could not be read.
    let titles: Vec<Option<String>> = cards
        .iter()
        .map(|(listed, person, _)| match &person.profile {
            Some(profile) => profile.title.clone(),
            None => (!listed.title.is_empty()).then(|| listed.title.clone()),
        })
        .collect();
    if json {
        let value: Vec<about::Card> = cards
            .iter()
            .zip(&titles)
            .map(|((listed, person, dm), title)| {
                let note = notes.of(&listed.id, &listed.handle, &listed.display);
                about::Card {
                    described: person.described(&listed.id, &listed.handle, &listed.display, &now),
                    title: title.as_deref(),
                    relation: note.and_then(|n| n.relation),
                    note: note.and_then(|n| n.note.as_deref()),
                    dm,
                }
            })
            .collect();
        return print_json(&value);
    }
    let style = Style::detect(no_color);
    let me = workspace.user_id.as_deref();
    to_stdout(|out| {
        for (index, ((listed, person, dm), title)) in cards.iter().zip(&titles).enumerate() {
            if index > 0 {
                writeln!(out)?;
            }
            let mut head = vec![style.bold(&format!("@{}", listed.display))];
            if listed.handle != listed.display {
                head.push(style.dim(&format!("@{}", listed.handle)));
            }
            if !listed.real.is_empty() && listed.real != listed.display {
                head.push(listed.real.clone());
            }
            if let Some(title) = title {
                head.push(style.dim(title));
            }
            writeln!(out, "{}", head.join("  "))?;
            let (dot, around) = around(person, &style, &now);
            writeln!(out, "  {dot} {around}")?;
            let words: Vec<&str> = notes
                .of(&listed.id, &listed.handle, &listed.display)
                .map(|note| {
                    note.relation
                        .map(about::Relation::word)
                        .into_iter()
                        .chain(note.note.as_deref().filter(|text| !text.trim().is_empty()))
                        .collect()
                })
                .unwrap_or_default();
            if !words.is_empty() {
                writeln!(out, "  noted: {}", words.join(" · "))?;
            }
            writeln!(out, "  DM: {}", dm.describe(&now))?;
            if let Some(channel) = &dm.channel {
                let list = MessageList {
                    messages: &dm.latest,
                    channel,
                    has_more: false,
                    show_author: true,
                    scope: Scope::History,
                    unread_from: None,
                };
                view::render_messages(&list, &Refs::none(), &names, &style, me, &now, out)?;
            }
        }
        Ok(())
    })
}

/// The people `slack about` describes, each once, in the order named.
fn about_people(client: &Client, names: &mut Names, targets: &[String]) -> Result<Vec<String>> {
    let asked: BTreeSet<&str> = targets.iter().map(String::as_str).collect();
    if asked.len() > about::MAX {
        bail!(
            "{} people; `slack about` takes {} at most, since each costs a search",
            asked.len(),
            about::MAX
        );
    }
    let mut users: Vec<String> = Vec::new();
    for target in targets {
        let name = target
            .strip_prefix('@')
            .ok_or_else(|| anyhow!("`{target}` is not an @person"))?;
        let user = names
            .user_id_by_name(client, name)?
            .ok_or_else(|| anyhow!("no one called @{name} in the workspace"))?;
        if !users.contains(&user) {
            users.push(user);
        }
    }
    Ok(users)
}

/// Whom `slack who` describes, in the order named: the people named, the
/// members of a channel named, else the people of the DMs visited last.
/// Bots, and you in a list you did not name yourself in, are left out.
fn who_people(
    client: &Client,
    names: &mut Names,
    targets: &[String],
    me: Option<&str>,
) -> Result<Vec<String>> {
    let mut users = Vec::new();
    if targets.is_empty() {
        let counts = counts::fetch(client)?;
        let dms: Vec<String> = counts
            .recent
            .iter()
            .filter(|id| {
                counts
                    .conversations
                    .iter()
                    .any(|c| &c.id == *id && c.kind == Kind::Im)
            })
            .take(WHO_RECENT)
            .cloned()
            .collect();
        names.resolve_channels(client, dms.clone())?;
        users.extend(
            dms.iter()
                .filter_map(|dm| names.dm_user(dm))
                .filter(|user| Some(*user) != me)
                .map(str::to_string),
        );
    }
    for target in targets {
        if let Some(name) = target.strip_prefix('@') {
            let user = names
                .user_id_by_name(client, name)?
                .ok_or_else(|| anyhow!("no one called @{name} in the workspace"))?;
            users.push(user);
        } else if let Some(name) = target.strip_prefix('#') {
            let channel = names
                .channel_id_by_name(client, name)?
                .ok_or_else(|| anyhow!("no channel named #{name} that you can see"))?;
            let members = directory::members(client, &channel, WHO_MEMBERS)?.ok_or_else(|| {
                anyhow!("#{name} has more than {WHO_MEMBERS} members; name the people instead: slack who @jane @bob")
            })?;
            names.resolve_users(client, members.clone())?;
            users.extend(presence::members(members, me, |user| {
                names.user(user).is_some_and(|u| u.is_bot)
            }));
        } else {
            bail!("`{target}` is not an @person or a #channel");
        }
    }
    presence::asked(users)
}

pub fn search(query: &str, limit: usize, json: bool, no_color: bool) -> Result<()> {
    let store = Workspaces::load()?;
    let (_, workspace) = store.default_workspace()?;
    let client = workspace.client();
    let mut names = Names::load();
    let found = search::fetch(&client, query, limit).and_then(|found| {
        search::name(&client, &mut names, &found.hits)?;
        Ok(found)
    });
    names.save();
    let found = found?;
    if json {
        let mut matches = Vec::with_capacity(found.hits.len());
        for hit in &found.hits {
            let mut value = serde_json::to_value(hit)?;
            value["name"] = json!(names.channel_label(&hit.channel));
            matches.push(value);
        }
        return print_json(&json!({
            "query": query,
            "total": found.total,
            "matches": matches,
        }));
    }
    if found.hits.is_empty() {
        println!("Nothing matches `{query}`.");
        return Ok(());
    }
    let style = Style::detect(no_color);
    let now = jiff::Zoned::now();
    let me = workspace.user_id.as_deref();
    to_stdout(|out| {
        for hit in &found.hits {
            writeln!(out, "{}", style.bold(&names.channel_label(&hit.channel)))?;
            let list = MessageList {
                messages: std::slice::from_ref(&hit.message),
                channel: &hit.channel,
                has_more: false,
                show_author: true,
                scope: Scope::Unread,
                unread_from: None,
            };
            view::render_messages(&list, &Refs::none(), &names, &style, me, &now, out)?;
            // Under the text, past the time, as `render_messages` indents it.
            let indent = view::format_ts(&hit.message.ts, &now).chars().count() + 6;
            writeln!(out, "{}{}", " ".repeat(indent), style.dim(&hit.permalink))?;
        }
        Ok(())
    })?;
    let shown = found.hits.len() as u64;
    if found.total > shown {
        // Beside the output, as the muted note of the view: a pipe gets the matches alone.
        eprintln!(
            "{}",
            style.dim(&format!(
                "the newest {shown} of {} matches; -n asks for more (up to {}), Slack's operators \
                 narrow it (in:#channel, from:@person, after:2026-10-01)",
                found.total,
                search::MAX_COUNT
            ))
        );
    }
    Ok(())
}

pub fn drafts(days: u64, json: bool) -> Result<()> {
    let store = Workspaces::load()?;
    let (team_id, workspace) = store.default_workspace()?;
    let client = workspace.client();
    let me = match &workspace.user_id {
        Some(id) => id.clone(),
        None => client.auth_test()?.user_id,
    };
    let mut names = Names::load();
    let pairs = drafts::pairs(&client, &mut names, team_id, &me, &workspace.url, days);
    names.save();
    let pairs = pairs?;
    if json {
        return print_json(&json!({ "days": days, "drafts": pairs }));
    }
    if pairs.is_empty() {
        println!("No draft saved from here in the last {days} days.");
        return Ok(());
    }
    let count = |outcome| pairs.iter().filter(|p| p.outcome == outcome).count();
    let now = jiff::Zoned::now();
    to_stdout(|out| {
        for pair in &pairs {
            let outcome = match (pair.outcome, pair.matched_by) {
                (drafts::Outcome::Unchanged, _) => "sent as written",
                (drafts::Outcome::Edited, Some(drafts::Match::Id)) => "edited, then sent",
                (drafts::Outcome::Edited, _) => "sent differently (your next message there)",
                (drafts::Outcome::NotSent, _) => "nothing sent there",
                (drafts::Outcome::Pending, _) => "nothing sent there yet",
                (drafts::Outcome::Unknown, _) => "could not tell",
            };
            let saved = view::format_ts(&format!("{}.000000", pair.saved_at), &now);
            writeln!(out, "{saved}  {}  {outcome}", pair.place)?;
            writeln!(out, "  draft:")?;
            for line in pair.draft.lines() {
                writeln!(out, "    {line}")?;
            }
            if let Some(sent) = pair
                .sent
                .as_ref()
                .filter(|_| pair.outcome == drafts::Outcome::Edited)
            {
                writeln!(out, "  sent:")?;
                for line in sent.lines() {
                    writeln!(out, "    {line}")?;
                }
            }
            if let Some(link) = &pair.permalink {
                writeln!(out, "  {link}")?;
            }
            writeln!(out)?;
        }
        Ok(())
    })?;
    // Beside the output, as the search's note: a pipe gets the pairs alone.
    eprintln!(
        "{} drafts: {} sent as written, {} edited, {} not sent, {} pending, {} unknown",
        pairs.len(),
        count(drafts::Outcome::Unchanged),
        count(drafts::Outcome::Edited),
        count(drafts::Outcome::NotSent),
        count(drafts::Outcome::Pending),
        count(drafts::Outcome::Unknown)
    );
    Ok(())
}

pub fn show(spec: &str, limit: usize, json: bool, no_color: bool) -> Result<()> {
    let store = Workspaces::load()?;
    let (team_id, workspace) = store.default_workspace()?;
    let client = workspace.client();
    let mut names = Names::load();
    let loaded = load_conversation(&client, &mut names, team_id, spec, limit);
    names.save();
    let (channel, page, last_read) = loaded?;
    if json {
        let value = json!({
            "channel": channel,
            "name": names.channel_label(&channel),
            "messages": page.messages,
            "has_more": page.has_more,
            "last_read": last_read,
        });
        print_json(&value)?;
        return Ok(());
    }
    let refs = Refs::of_messages(&channel, &page.messages);
    let latest = page.messages.last().map(|m| m.ts.as_str());
    let threads = Refs::of_messages(&channel, &page.messages).into_threads();
    if let Err(err) = lastview::remember_conversation(team_id, &channel, latest, threads) {
        crate::warn::warn(format!(
            "could not record the conversation for `slack read` and `slack thread`: {err:#}"
        ));
    }
    let style = Style::detect(no_color);
    let new = page
        .messages
        .iter()
        .filter(|m| view::is_new(m, last_read.as_deref()))
        .count();
    let mut count = match page.messages.len() {
        0 => "no messages".to_string(),
        n if page.has_more => format!("last {n} messages"),
        1 => "1 message".to_string(),
        n => format!("{n} messages"),
    };
    if new > 0 {
        count.push_str(&format!(", {new} new"));
    }
    let list = MessageList {
        messages: &page.messages,
        channel: &channel,
        has_more: page.has_more,
        show_author: true,
        scope: Scope::History,
        unread_from: last_read.as_deref(),
    };
    let now = jiff::Zoned::now();
    let me = workspace.user_id.as_deref();
    to_stdout(|out| {
        writeln!(
            out,
            "{}  {}",
            style.bold(&names.channel_label(&channel)),
            style.dim(&format!("({count})"))
        )?;
        if page.messages.is_empty() {
            return Ok(());
        }
        view::render_messages(&list, &refs, &names, &style, me, &now, out)?;
        writeln!(
            out,
            "{}",
            style.dim(&format!(
                "reply with: slack send {} \"…\"",
                send_target(&names, &channel)
            ))
        )
    })
}

/// A conversation argument, its recent messages, and its read cursor
/// (the newest unread messages are the ones after it).
fn load_conversation(
    client: &Client,
    names: &mut Names,
    team_id: &str,
    spec: &str,
    limit: usize,
) -> Result<(String, history::Unread, Option<String>)> {
    let target = target::resolve(client, names, team_id, spec)?;
    if target.thread_ts.is_some() {
        bail!(
            "`slack show` takes a #channel, an @person or a conversation id; `slack thread` shows \
             a thread"
        );
    }
    let channel = target.channel;
    let (page, info) = std::thread::scope(|scope| {
        let info = scope.spawn(|| client.call("conversations.info", &[("channel", &channel)]));
        let page = history::fetch(client, &channel, None, limit);
        // A panic in the info thread is a bug, not a condition to handle.
        (page, info.join().expect("the info thread panicked"))
    });
    let page = page?;
    let last_read = info?
        .pointer("/channel/last_read")
        .and_then(Value::as_str)
        .filter(|cursor| history::is_usable_cursor(cursor))
        .map(str::to_string);
    let mut people = BTreeSet::new();
    let mut places = BTreeSet::from([channel.clone()]);
    for message in &page.messages {
        view::collect_names(&mut people, &mut places, message);
    }
    names.resolve_channels(client, places)?;
    people.extend(names.channel(&channel).and_then(|c| c.user.clone()));
    names.resolve_users(client, people)?;
    Ok((channel, page, last_read))
}

/// The conversation as a command-line target: `'#name'` (quoted, since
/// zsh reads `#` as a comment), `@person`, or the id of a group message,
/// which has no name to type.
fn send_target(names: &Names, channel: &str) -> String {
    match names.channel(channel) {
        Some(c) if c.is_im => names.channel_label(channel),
        Some(c) if !c.is_mpim && !c.name.is_empty() => format!("'#{}'", c.name),
        _ => channel.to_string(),
    }
}

pub fn watch(settle: u64, timeout: u64, command: Vec<String>) -> Result<()> {
    let store = Workspaces::load()?;
    let (_, workspace) = store.default_workspace()?;
    let client = workspace.client();
    let identity = client.auth_test()?;
    let options = crate::watch::Options {
        settle: Duration::from_secs(settle),
        timeout: Duration::from_secs(timeout),
        command,
    };
    crate::watch::run(&client, &identity, &options)
}

pub fn read(targets: &[String]) -> Result<()> {
    let store = Workspaces::load()?;
    let (team_id, workspace) = store.default_workspace()?;
    let mut names = Names::load();
    let result = read::run(&workspace.client(), &mut names, team_id, targets);
    names.save();
    result
}

pub fn whoami(json: bool) -> Result<()> {
    let store = Workspaces::load()?;
    let (team_id, workspace) = store.default_workspace()?;
    match workspace.client().auth_test() {
        Ok(identity) => {
            if json {
                let mut value = serde_json::to_value(&identity)?;
                value["status"] = json!("ok");
                print_json(&value)?;
            } else {
                println!("{} ({})", identity.team, identity.team_id);
                println!("  User: {} ({})", identity.user, identity.user_id);
                println!("  URL: {}", identity.url);
                println!("  Status: verified");
            }
            Ok(())
        }
        Err(api::Error::Auth { code }) => {
            if json {
                let value = json!({
                    "team_id": team_id,
                    "team": workspace.name,
                    "user_id": workspace.user_id,
                    "url": workspace.url,
                    "status": "auth_failed",
                    "error": code,
                });
                print_json(&value)?;
            } else {
                println!("{} ({})", workspace.name, team_id);
                if let Some(user_id) = &workspace.user_id {
                    println!("  User: {user_id} (as saved at login)");
                }
                println!("  URL: {}", workspace.url);
                println!("  Status: authentication failed ({code})");
            }
            Err(api::Error::Auth { code }.into())
        }
        Err(err) => Err(err.into()),
    }
}

pub fn login(headless: bool, timeout_secs: u64) -> Result<()> {
    let profile_dir = chrome::profile_dir()?;
    let mut browser = chrome::launch(&profile_dir, headless)?;
    let mut session = cdp::Session::connect(&browser.page_ws_url()?)
        .context("could not attach to the browser")?;

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut rejected = HashSet::new();
    let (verified, refused) = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("{}", timeout_advice(headless));
        }
        let options = capture::Options {
            timeout: remaining,
            headless,
            rejected: rejected.clone(),
        };
        let captured =
            match capture::capture(&mut session, &options, &mut |line| eprintln!("{line}")) {
                Ok(captured) => captured,
                Err(capture::Error::Timeout) => bail!("{}", timeout_advice(headless)),
                Err(err) => return Err(err.into()),
            };
        let (verified, refused) = verify(captured)?;
        rejected.extend(refused.iter().map(|(_, _, xoxc)| xoxc.clone()));
        if !verified.is_empty() {
            break (verified, refused);
        }
        // The browser profile outlives the Slack session it holds: Slack can
        // expire or revoke it while the profile still carries the old tokens.
        if headless {
            bail!(
                "the saved browser session has expired; run `slack login` without --headless and \
                 sign in again"
            );
        }
        eprintln!("The saved session has expired. Sign in again in the browser window…");
    };
    session.close_browser();
    browser.stop();

    let mut store = Workspaces::load()?;
    for (identity, workspace) in &verified {
        store.upsert(&identity.team_id, workspace.clone());
    }
    store.save()?;
    for (identity, _) in &verified {
        let marker = if store.default.as_deref() == Some(&identity.team_id) {
            " (default)"
        } else {
            ""
        };
        println!(
            "Signed in to {} as {} ({}){marker}",
            identity.team, identity.user, identity.user_id
        );
    }
    for (url, code, _) in &refused {
        eprintln!("warning: Slack refused the captured session for {url} ({code}); skipped");
    }
    Ok(())
}

pub fn logout(keep_browser_session: bool) -> Result<()> {
    if Workspaces::remove()? {
        println!("Removed the saved workspaces.");
    } else {
        println!("No saved workspaces.");
    }
    if keep_browser_session {
        println!(
            "Kept the browser profile: `slack login --headless` can still sign in without a prompt."
        );
        return Ok(());
    }
    let profile_dir = chrome::profile_dir()?;
    match chrome::clear_profile(&profile_dir)? {
        ClearOutcome::Cleared => println!("Deleted the browser profile."),
        ClearOutcome::Absent => println!("No browser profile to delete."),
        ClearOutcome::NotOurs => eprintln!(
            "warning: {} was not created by slack and was left in place",
            profile_dir.display()
        ),
    }
    Ok(())
}

type Verified = Vec<(Identity, Workspace)>;
/// Workspace URL, Slack's error code, the refused token.
type Refused = Vec<(String, String, String)>;

/// Check every captured workspace with `auth.test` before anything is
/// saved. Partial success is success: a stale token on one workspace must
/// not lose the others.
fn verify(captured: capture::Capture) -> Result<(Verified, Refused)> {
    let mut verified = Vec::new();
    let mut refused = Vec::new();
    for workspace in captured.workspaces {
        let client = Client::new(
            &workspace.url,
            &Credentials {
                xoxc: &workspace.xoxc,
                xoxd: &captured.xoxd,
            },
        );
        match client.auth_test() {
            Ok(identity) => {
                let saved = Workspace {
                    name: identity.team.clone(),
                    url: workspace.url,
                    user_id: Some(identity.user_id.clone()),
                    xoxc: workspace.xoxc,
                    xoxd: captured.xoxd.clone(),
                };
                verified.push((identity, saved));
            }
            Err(api::Error::Auth { code }) => refused.push((workspace.url, code, workspace.xoxc)),
            Err(err) => return Err(err).context("could not verify the captured session"),
        }
    }
    Ok((verified, refused))
}

fn timeout_advice(headless: bool) -> &'static str {
    if headless {
        "no Slack session was detected before the timeout; the saved browser session has probably \
         expired, run `slack login` without --headless and sign in again"
    } else {
        "no Slack session was detected before the timeout; make sure you completed the sign-in in \
         the browser window"
    }
}
