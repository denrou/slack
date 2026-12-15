//! `slack download`: the files posted with a message, saved in a folder.
//! The message is read again for its files' links (`conversations.replies`,
//! which takes the ts of any message, in a thread or not), since no output
//! carries them: they are of no use without the session cookie, and
//! `Client::download` is the one place that sends it with them.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use crate::api::{self, Client};
use crate::names::Names;
use crate::{paths, target};

const METHOD: &str = "conversations.replies";

/// A file of the message, as Slack describes it.
#[derive(Debug, PartialEq, Eq)]
struct Posted {
    /// The name the file was posted under; its title is free text.
    name: String,
    /// Where its bytes are, or why Slack gives none.
    source: Result<Source, String>,
}

#[derive(Debug, PartialEq, Eq)]
struct Source {
    url: String,
    size: u64,
    /// The file is itself a web page.
    page: bool,
}

/// Saves the files of the message `spec` names in `dir`, created when
/// missing, and prints the path of each. Every file is tried; the run
/// fails when one could not be saved.
pub fn run(
    client: &Client,
    names: &mut Names,
    team_id: &str,
    spec: &str,
    ts: Option<&str>,
    dir: &Path,
) -> Result<()> {
    let (channel, ts) = target::message(client, names, team_id, spec, ts)?;
    let message = find(client, &channel, &ts)?;
    let posted = files_of(&message);
    if posted.is_empty() {
        bail!("that message has no file");
    }
    let paths: Vec<PathBuf> = local_names(&posted)
        .into_iter()
        .map(|name| dir.join(name))
        .collect();
    // Before any download: a run that stops at the second file on a name
    // already taken would leave the first one behind for nothing.
    for (file, path) in posted.iter().zip(&paths) {
        if file.source.is_ok() && exists(path) {
            bail!(
                "`{}` already exists; move it, or save in another folder with --dir",
                path.display()
            );
        }
    }
    fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    let total = posted.len();
    let mut failed = 0;
    for (file, path) in posted.iter().zip(&paths) {
        let saved = match &file.source {
            Ok(source) => save(client, source, path),
            Err(reason) => Err(anyhow!("{reason}")),
        };
        match saved {
            Ok(()) => println!("{}", path.display()),
            Err(err) => {
                let err = err.context(format!("could not save {}", file.name));
                if total == 1 {
                    return Err(err);
                }
                // Each one said as it fails: the final error only counts.
                crate::warn::warn(format!("{err:#}"));
                failed += 1;
            }
        }
    }
    if failed > 0 {
        bail!("{failed} of the {total} files were not saved");
    }
    Ok(())
}

/// The message at `ts`, which may be a thread's root, a reply or neither.
fn find(client: &Client, channel: &str, ts: &str) -> Result<Value> {
    let params = [
        ("channel", channel),
        ("ts", ts),
        ("oldest", ts),
        ("latest", ts),
        ("inclusive", "true"),
        ("limit", "10"),
    ];
    let missing = || anyhow!("no message at {ts} in that conversation");
    let body = match client.call(METHOD, &params) {
        Err(api::Error::Slack { code, .. }) if code == "thread_not_found" => {
            return Err(missing());
        }
        other => other?,
    };
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| api::Error::Shape {
            method: METHOD.to_string(),
            reason: "no `messages` array".to_string(),
        })?;
    // The thread's root may come with a reply asked for: the ts decides.
    messages
        .iter()
        .find(|message| message.get("ts").and_then(Value::as_str) == Some(ts))
        .cloned()
        .ok_or_else(missing)
}

fn files_of(message: &Value) -> Vec<Posted> {
    message
        .get("files")
        .and_then(Value::as_array)
        .map(|files| files.iter().map(posted).collect())
        .unwrap_or_default()
}

fn posted(raw: &Value) -> Posted {
    let string = |name: &str| {
        raw.get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let name = string("name")
        .or_else(|| string("title"))
        .unwrap_or("a file")
        .to_string();
    let source = match string("mode") {
        Some("tombstone") => Err("it was deleted".to_string()),
        Some("hidden_by_limit") => {
            Err("Slack hides it, as older than the workspace's plan shows".to_string())
        }
        _ if raw.get("is_external").and_then(Value::as_bool) == Some(true) => Err(format!(
            "it is stored outside Slack ({}); open it from the Slack app",
            string("external_type").unwrap_or("a link")
        )),
        _ if string("filetype") == Some("quip") => {
            Err("it is a canvas, which Slack shows but does not serve as a file".to_string())
        }
        _ => string("url_private_download")
            .or_else(|| string("url_private"))
            .map(|url| Source {
                url: url.to_string(),
                size: raw.get("size").and_then(Value::as_u64).unwrap_or(0),
                page: string("mimetype").is_some_and(|mime| mime.starts_with("text/html")),
            })
            .ok_or_else(|| "Slack gives no link to it".to_string()),
    };
    Posted { name, source }
}

/// The name each file is saved under: its own, made safe, and made
/// unique in the message, since pasted screenshots are all `image.png`.
/// Compared without case, as the Mac's disk does.
fn local_names(posted: &[Posted]) -> Vec<String> {
    let mut taken = HashSet::new();
    posted
        .iter()
        .map(|file| {
            let name = safe_name(&file.name);
            let unique = (1..)
                .map(|n| numbered(&name, n))
                .find(|candidate| !taken.contains(&candidate.to_lowercase()))
                .unwrap_or(name);
            taken.insert(unique.to_lowercase());
            unique
        })
        .collect()
}

/// `image.png`, then `image (2).png`: the number goes before the
/// extension, which the system viewer goes by.
fn numbered(name: &str, n: u32) -> String {
    if n == 1 {
        return name.to_string();
    }
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => format!("{stem} ({n}).{extension}"),
        _ => format!("{name} ({n})"),
    }
}

/// The name as one path component, never a hidden file, and drawn as it
/// is: whoever posted the file chose it, so it must not climb out of the
/// folder nor show another extension than its own.
fn safe_name(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() || redraws(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    // Spaces and dots together: ` .envrc` is a hidden file once trimmed.
    let name = name
        .trim_start_matches(|c: char| c == '.' || c.is_whitespace())
        .trim_end();
    if name.is_empty() {
        "file".to_string()
    } else {
        name.to_string()
    }
}

/// The bidi overrides and isolates and the zero-width marks, which change
/// how the rest of a name is drawn: `invoice\u{202E}fdp.exe` shows as a PDF.
/// Not U+202F, the narrow space macOS puts before PM in a screenshot's name.
fn redraws(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}'
    )
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Written beside the file under a hidden name and renamed once whole,
/// so a broken download never passes for the file.
fn save(client: &Client, source: &Source, path: &Path) -> Result<()> {
    let partial = partial(path);
    let written = paths::create_new_private(&partial)
        .with_context(|| format!("could not write {}", partial.display()))
        .and_then(|mut sink| {
            Ok(client.download(&source.url, source.size, source.page, &mut sink)?)
        })
        .and_then(|_| quarantine(&partial));
    let renamed = written.and_then(|()| {
        // Checked again: the download may have taken minutes.
        if exists(path) {
            bail!(
                "`{}` appeared meanwhile, and was left alone",
                path.display()
            );
        }
        fs::rename(&partial, path).with_context(|| format!("could not write {}", path.display()))
    });
    if renamed.is_err() {
        let _ = fs::remove_file(&partial);
    }
    renamed
}

/// `.<name>.<pid>.part`: hidden, and never a file already there, which
/// `create_new_private` would refuse rather than truncate.
fn partial(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!(".{name}.{}.part", std::process::id()))
}

/// Mark the file as downloaded from the internet, as a browser does, so
/// macOS asks before it runs anything opened from it: whoever posted it
/// chose what it is. Deliberate: a file that cannot be marked is not
/// handed over.
#[cfg(target_os = "macos")]
fn quarantine(path: &Path) -> Result<()> {
    use std::process::{Command, Stdio};
    use std::time::SystemTime;

    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let status = Command::new("/usr/bin/xattr")
        .args([
            "-w",
            "com.apple.quarantine",
            &format!("0081;{now:x};slack;"),
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("could not run xattr to mark the download")?;
    if !status.success() {
        bail!("could not mark {} as downloaded", path.display());
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn quarantine(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn named(name: &str) -> Posted {
        Posted {
            name: name.to_string(),
            source: Err(String::new()),
        }
    }

    #[test]
    fn a_file_is_fetched_from_its_download_link() {
        let file = posted(&json!({
            "id": "F1", "name": "report.csv", "title": "Weekly report", "mimetype": "text/csv",
            "size": 1234,
            "url_private": "https://files.slack.com/files-pri/T1-F1/report.csv",
            "url_private_download": "https://files.slack.com/files-pri/T1-F1/download/report.csv"
        }));
        assert_eq!(
            file,
            Posted {
                name: "report.csv".to_string(),
                source: Ok(Source {
                    url: "https://files.slack.com/files-pri/T1-F1/download/report.csv".to_string(),
                    size: 1234,
                    page: false,
                }),
            },
            "the name, not the title; the download link first"
        );
        let snippet = posted(&json!({
            "name": "page.html", "mimetype": "text/html; charset=utf-8",
            "url_private": "https://files.slack.com/files-pri/T1-F2/page.html"
        }));
        let source = snippet.source.unwrap();
        assert!(
            source.page,
            "a web page is the file here, not a dead session"
        );
        assert_eq!(source.size, 0);
    }

    #[test]
    fn a_file_without_bytes_says_why() {
        let reason = |raw: Value| posted(&raw).source.unwrap_err();
        assert!(reason(json!({"id": "F1", "mode": "tombstone"})).contains("deleted"));
        assert!(
            reason(json!({"name": "old.pdf", "mode": "hidden_by_limit"})).contains("plan"),
            "the free plan hides what is older than 90 days"
        );
        assert!(
            reason(
                json!({"name": "Spec", "is_external": true, "external_type": "gdrive",
                          "url_private": "https://docs.google.com/x"})
            )
            .contains("outside Slack (gdrive)")
        );
        assert!(reason(json!({"name": "Notes", "filetype": "quip"})).contains("canvas"));
        assert!(reason(json!({"name": "x.png"})).contains("no link"));
        assert_eq!(posted(&json!({"mode": "tombstone"})).name, "a file");
    }

    #[test]
    fn a_message_without_files_has_none() {
        assert!(files_of(&json!({"ts": "1.2", "text": "hi"})).is_empty());
        assert_eq!(
            files_of(&json!({"files": [{"name": "a.txt"}, {"mode": "tombstone"}]})).len(),
            2,
            "a deleted file is listed, to be reported"
        );
    }

    #[test]
    fn a_name_never_leaves_the_folder() {
        assert_eq!(
            safe_name("../../.ssh/authorized_keys"),
            "_.._.ssh_authorized_keys"
        );
        assert_eq!(safe_name(".bashrc"), "bashrc");
        assert_eq!(safe_name("a\\b\nc"), "a_b_c");
        assert_eq!(safe_name("..."), "file");
        assert_eq!(safe_name(""), "file");
        assert_eq!(safe_name("Rapport été.pdf"), "Rapport été.pdf");
        assert_eq!(safe_name(" .envrc"), "envrc", "spaces do not shield a dot");
        assert_eq!(safe_name(" .. "), "file");
        assert_eq!(safe_name(". . .x"), "x");
        assert_eq!(safe_name("invoice\u{202E}fdp.exe"), "invoice_fdp.exe");
        assert_eq!(
            safe_name("Screenshot 2026-12-15 at 1.20.03\u{202F}PM.png"),
            "Screenshot 2026-12-15 at 1.20.03\u{202F}PM.png"
        );
    }

    #[test]
    fn names_in_one_message_are_made_unique() {
        let files = [
            named("image.png"),
            named("Image.png"),
            named("image.png"),
            named("notes"),
            named("notes"),
            named("archive.tar.gz"),
            named("archive.tar.gz"),
        ];
        assert_eq!(
            local_names(&files),
            [
                "image.png",
                "Image (2).png",
                "image (3).png",
                "notes",
                "notes (2)",
                "archive.tar.gz",
                "archive.tar (2).gz",
            ]
        );
    }

    #[test]
    fn a_partial_copy_is_hidden_beside_the_file() {
        let partial = partial(Path::new("/tmp/out/report.csv"));
        assert_eq!(partial.parent(), Some(Path::new("/tmp/out")));
        let name = partial.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with(".report.csv.") && name.ends_with(".part"),
            "{name}"
        );
    }
}
