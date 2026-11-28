//! What a conversation left behind that is worth going back to: the Artifacts it
//! published and the links that were written in it. Read from the whole transcript,
//! on demand — never in the gather.

use super::jsonl::{self, JsonlEntry};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

/// One Artifact, however many times the conversation published to it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ArtifactRef {
    pub url: String,
    /// The title a publish gave it, else the name of the last file published.
    pub title: String,
    /// The newest version a result reported; `None` when only its creation was seen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// ISO 8601 time of the newest publish.
    pub updated_at: String,
}

/// A link written in a message.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct LinkRef {
    pub url: String,
    /// `user` or `assistant` — who wrote the message it was last seen in.
    pub role: String,
    pub at: String,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ConvWork {
    /// Newest first.
    pub artifacts: Vec<ArtifactRef>,
    /// Newest first, one entry per URL.
    pub links: Vec<LinkRef>,
}

struct Publish {
    title: Option<String>,
    file: Option<String>,
    at: String,
}

/// Fold transcript lines into the conversation's artifacts and links. Pure.
pub fn scan_lines<I: IntoIterator<Item = String>>(lines: I) -> ConvWork {
    let mut pending: HashMap<String, Publish> = HashMap::new();
    let mut artifacts: Vec<ArtifactRef> = Vec::new();
    let mut links: Vec<LinkRef> = Vec::new();

    for line in lines {
        // Cheap gate: most of a transcript is tool output with neither.
        if !line.contains("\"Artifact\"") && !line.contains("http") {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<JsonlEntry>(&line) else {
            continue;
        };
        if entry.entry_type != "assistant" && entry.entry_type != "user" {
            continue;
        }
        let at = entry.timestamp.clone().unwrap_or_default();
        let Some(content) = entry.message.and_then(|m| m.content) else {
            continue;
        };

        // Links come from what was SAID — message text — never from tool input or
        // output, which would list every URL a curl or a search touched.
        let mut texts: Vec<&str> = Vec::new();
        if let Some(s) = content.as_str() {
            texts.push(s);
        }
        for block in content.as_array().map(Vec::as_slice).unwrap_or_default() {
            match block.get("type").and_then(|t| t.as_str()) {
                Some("text") => {
                    if let Some(t) = block.get("text").and_then(|t| t.as_str()) {
                        texts.push(t);
                    }
                }
                Some("tool_use")
                    if block.get("name").and_then(|n| n.as_str()) == Some("Artifact") =>
                {
                    let input = block.get("input");
                    let get = |k: &str| {
                        input
                            .and_then(|i| i.get(k))
                            .and_then(|v| v.as_str())
                            .map(String::from)
                    };
                    let is_publish = get("action").is_none_or(|a| a == "publish");
                    let is_asset = input
                        .and_then(|i| i.get("asset"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if let (true, false, Some(id)) = (
                        is_publish,
                        is_asset,
                        block.get("id").and_then(|v| v.as_str()),
                    ) {
                        pending.insert(
                            id.to_string(),
                            Publish {
                                title: get("title").filter(|t| !t.is_empty()),
                                file: get("file_path")
                                    .map(|p| p.rsplit('/').next().unwrap_or(&p).to_string()),
                                at: at.clone(),
                            },
                        );
                    }
                }
                Some("tool_result") => {
                    let Some(publish) = block
                        .get("tool_use_id")
                        .and_then(|v| v.as_str())
                        .and_then(|id| pending.remove(id))
                    else {
                        continue;
                    };
                    let body = block
                        .get("content")
                        .map(jsonl::tool_result_text)
                        .unwrap_or_default();
                    // No link in the result ⇒ the publish did not happen.
                    let (Some(url), outcome) = jsonl::artifact_outcome(&body) else {
                        continue;
                    };
                    let version = outcome
                        .as_deref()
                        .and_then(|o| o.strip_prefix("version "))
                        .and_then(|n| n.parse().ok());
                    match artifacts.iter_mut().find(|a| a.url == url) {
                        Some(a) => {
                            if let Some(t) = publish.title {
                                a.title = t;
                            }
                            a.version = version.or(a.version);
                            a.updated_at = publish.at;
                        }
                        None => artifacts.push(ArtifactRef {
                            url,
                            title: publish
                                .title
                                .or(publish.file)
                                .unwrap_or_else(|| "Untitled".to_string()),
                            version,
                            updated_at: publish.at,
                        }),
                    }
                }
                _ => {}
            }
        }

        for text in texts {
            if text.contains("<task-notification>") {
                continue;
            }
            for url in urls_in(text) {
                links.retain(|l| l.url != url);
                links.push(LinkRef {
                    url,
                    role: entry.entry_type.clone(),
                    at: at.clone(),
                });
            }
        }
    }

    artifacts.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    links.reverse();
    ConvWork { artifacts, links }
}

/// Every `http(s)://` URL in `text`, without the punctuation that follows one in prose.
pub fn urls_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("http") {
        let tail = &rest[i..];
        let scheme = if tail.starts_with("https://") {
            8
        } else if tail.starts_with("http://") {
            7
        } else {
            rest = &rest[i + 4..];
            continue;
        };
        let end = tail
            .find(|c: char| c.is_whitespace() || "<>\"'`\\|{}^".contains(c))
            .unwrap_or(tail.len());
        let mut url = &tail[..end];
        while let Some(last) = url.chars().last() {
            let unbalanced = |open: char, close: char| {
                last == close && url.matches(close).count() > url.matches(open).count()
            };
            if ".,;:!?*_…".contains(last) || unbalanced('(', ')') || unbalanced('[', ']') {
                url = &url[..url.len() - last.len_utf8()];
            } else {
                break;
            }
        }
        // A scheme with no host is not a link (`http://` or `https://…` in a sentence
        // about URLs).
        let host = url[scheme..].split('/').next().unwrap_or("");
        if host.chars().any(|c| c.is_ascii_alphanumeric()) && !out.iter().any(|u| u == url) {
            out.push(url.to_string());
        }
        rest = &tail[end.max(scheme)..];
    }
    out
}

/// A transcript's artifacts and links, cached on its mtime for the life of the process:
/// the project list asks for dozens of transcripts at once, most of them unchanged.
pub fn for_transcript(path: &Path) -> ConvWork {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (SystemTime, ConvWork)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    if let (Some(mtime), Ok(map)) = (mtime, cache.lock()) {
        if let Some((seen, work)) = map.get(path) {
            if *seen == mtime {
                return work.clone();
            }
        }
    }
    use std::io::BufRead;
    let Ok(file) = std::fs::File::open(path) else {
        return ConvWork::default();
    };
    let work = scan_lines(std::io::BufReader::new(file).lines().map_while(Result::ok));
    if let (Some(mtime), Ok(mut map)) = (mtime, cache.lock()) {
        map.insert(path.to_path_buf(), (mtime, work.clone()));
    }
    work
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(lines: &[&str]) -> ConvWork {
        scan_lines(lines.iter().map(|l| l.to_string()))
    }

    #[test]
    fn publishes_to_one_artifact_are_one_row() {
        let w = scan(&[
            r#"{"type":"assistant","timestamp":"2026-01-01T10:00:00Z","message":{"content":[{"type":"tool_use","id":"t1","name":"Artifact","input":{"type_url":"https://claude.ai/artifact/TYPE","title":"Screens"}}]}}"#,
            r#"{"type":"user","timestamp":"2026-01-01T10:00:01Z","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"Created a new Artifact at https://claude.ai/artifact/NEW (version 1-a) from the Artifact type https://claude.ai/artifact/TYPE"}]}}"#,
            r#"{"type":"assistant","timestamp":"2026-01-01T11:00:00Z","message":{"content":[{"type":"tool_use","id":"t2","name":"Artifact","input":{"url":"https://claude.ai/artifact/NEW","file_path":"/x/a.html"}}]}}"#,
            r#"{"type":"user","timestamp":"2026-01-01T11:00:01Z","message":{"content":[{"type":"tool_result","tool_use_id":"t2","content":"Updated the Artifact at https://claude.ai/artifact/NEW (Version 4, version id 2-b) with /x/a.html"}]}}"#,
            // An asset upload and a read are not versions; a refused publish is nothing.
            r#"{"type":"assistant","timestamp":"2026-01-01T12:00:00Z","message":{"content":[{"type":"tool_use","id":"t3","name":"Artifact","input":{"url":"https://claude.ai/artifact/NEW","file_path":"/x/i.svg","asset":true}},{"type":"tool_use","id":"t4","name":"Artifact","input":{"action":"read","url":"https://claude.ai/artifact/OTHER"}},{"type":"tool_use","id":"t5","name":"Artifact","input":{"file_path":"/x/b.html"}}]}}"#,
            r#"{"type":"user","timestamp":"2026-01-01T12:00:01Z","message":{"content":[{"type":"tool_result","tool_use_id":"t5","content":"Publish refused: read it first"}]}}"#,
        ]);
        assert_eq!(
            w.artifacts,
            vec![ArtifactRef {
                url: "https://claude.ai/artifact/NEW".into(),
                title: "Screens".into(),
                version: Some(4),
                updated_at: "2026-01-01T11:00:00Z".into(),
            }]
        );
    }

    #[test]
    fn links_come_from_message_text_only_newest_first_once_each() {
        let w = scan(&[
            r#"{"type":"user","timestamp":"t1","message":{"content":"see https://a.io/x and https://b.io."}}"#,
            r#"{"type":"assistant","timestamp":"t2","message":{"content":[{"type":"text","text":"PR: [#5](https://a.io/x), dev at http://localhost:3000/."},{"type":"tool_use","id":"b","name":"Bash","input":{"command":"curl https://tool.io"}}]}}"#,
            r#"{"type":"user","timestamp":"t3","message":{"content":[{"type":"tool_result","tool_use_id":"b","content":"https://output.io"}]}}"#,
        ]);
        let got: Vec<(&str, &str)> = w
            .links
            .iter()
            .map(|l| (l.url.as_str(), l.role.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("http://localhost:3000/", "assistant"),
                ("https://a.io/x", "assistant"),
                ("https://b.io", "user"),
            ]
        );
    }

    #[test]
    fn urls_lose_prose_punctuation_but_keep_balanced_parens() {
        assert_eq!(
            urls_in(
                "(https://en.wikipedia.org/wiki/Rust_(language)), **https://x.io/a_b**; http:// no"
            ),
            vec![
                "https://en.wikipedia.org/wiki/Rust_(language)",
                "https://x.io/a_b"
            ]
        );
    }
}
