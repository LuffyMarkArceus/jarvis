//! Deterministic intent routing.
//!
//! # Why this exists
//!
//! Small local models cannot reliably decide *whether* a request needs a
//! tool, let alone which one. Measured against `llama3.2:1b` on this
//! machine, asking the model to classify a request gives the right answer
//! roughly a third of the time: "what is 2+2?" is classified as
//! `SYSTEM_INFO` as often as `CHAT`, and the model reaches for a tool even
//! for pure chit-chat. Tool *selection* therefore happens here, in code,
//! where it is exact, fast, testable and auditable.
//!
//! The model is still used for everything the router cannot decide:
//! `Route::Model` hands it the tool catalogue and lets it try. That path is
//! strictly a fallback - the common cases never reach it.
//!
//! # Precedence
//!
//! 1. Explicit slash commands (`/list /tmp`, `/find *.rs`, `/run <cmd>`)
//! 2. `run` / `execute` / `eval` followed by a command
//! 3. A search (`find files containing X`, `grep for X in <dir>`)
//! 4. A question about one path's size or metadata
//! 5. A path mentioned in the request -> list it or read it
//! 6. System-information requests
//! 7. Questions about running processes
//! 8. `open` / `launch` / `start` followed by an application
//! 9. "list the files" with no path -> the current directory
//! 10. Requests that need the outside world (a web lookup or an external
//!     fact) -> `Route::Model`, with web tools offered by the planner
//! 11. Anything that smells like a machine action -> `Route::Model`
//! 12. Everything else -> `Route::Direct` (pure conversation)
//!
//! The rule for the web is deliberately about the *domain* ("this needs a
//! source") rather than about individual sites. Site-specific rules do not
//! scale and have to be added every time the model meets a new question.
//!
//! # Relationship to the planner
//!
//! The router answers *what kind of request is this*. [`crate::planner`]
//! answers *which tools can serve it*. They share [`needs_web`] and
//! [`needs_source`] so a request is never routed to a path whose only useful
//! tool has been filtered out.

use serde_json::{json, Value};
use std::path::Path;

/// What the orchestrator should do with a user request.
#[derive(Debug, Clone, PartialEq)]
pub enum Route {
    /// Pure conversation. Answer with the model, no tools involved.
    Direct,
    /// A specific tool call was identified with high confidence.
    Tool { name: String, args: Value },
    /// Ambiguous, but the request looks like it needs a tool. Let the model
    /// choose from the catalogue.
    Model,
}

/// Determiners that may precede an application name ("open **the** firefox").
const APP_ARTICLES: &[&str] = &[
    "the", "a", "an", "my", "your", "our", "their", "its", "his", "her", "some",
];

/// Words that never form part of an application name.
const APP_STOPWORDS: &[&str] = &[
    "browser",
    "app",
    "application",
    "window",
    "tab",
    "file",
    "files",
    "folder",
    "folders",
    "directory",
    "for",
    "me",
    "please",
    "and",
    "in",
    "on",
    "at",
    "of",
    "to",
    "from",
    "with",
    "by",
    "as",
    "can",
    "you",
    "could",
    "would",
    "should",
    "i",
    "we",
    "it",
    "they",
    "them",
    "using",
    "via",
    "kindly",
    "now",
    "then",
    "up",
    "down",
    "again",
    "all",
    "not",
    "no",
    "so",
    "if",
    "when",
    "while",
    "because",
    "but",
    "or",
    "is",
    "are",
    "was",
    "were",
    "be",
    "been",
    "do",
    "does",
    "did",
    "have",
    "has",
    "had",
    "will",
    "still",
    "also",
    "too",
    "very",
    "just",
    "really",
    "actually",
    "maybe",
    "there",
    "here",
];

/// Tokens that indicate the user wants to list a directory.
const LISTING_WORDS: &[&str] = &[
    "list",
    "ls",
    "directory",
    "directories",
    "folder",
    "folders",
    "dir",
    "dirs",
    "subdirectory",
    "subdirectories",
];

/// Tokens that indicate the user wants the contents of a file.
const READING_WORDS: &[&str] = &[
    "read", "cat", "contents", "content", "inside", "print", "head",
];

/// Phrases that identify a request for machine specs.
const SYSTEM_INFO_PHRASES: &[&str] = &[
    "operating system",
    "system info",
    "system specs",
    "system information",
    "system architecture",
    "machine architecture",
    "cpu architecture",
    "processor architecture",
    "hostname",
    "host name",
    "computer name",
    "kernel version",
    "what os am i",
    "which os am i",
    "am i running linux",
    "am i running windows",
];

/// Tokens that suggest the user wants something done on the machine.
///
/// `find`, `search` and `grep` are deliberately absent: the search route
/// above already claims every phrasing they can honestly handle, and what
/// remains ("find me a joke") is conversation. Sending that to the model
/// with a tool catalogue is how a request for a joke ends up reading a
/// README.
const ACTION_WORDS: &[&str] = &[
    "check",
    "install",
    "download",
    "fetch",
    "create",
    "delete",
    "remove",
    "copy",
    "move",
    "rename",
    "count",
    "monitor",
    "watch",
    "restart",
    "kill",
    "docker",
    "systemctl",
    "git",
    "ping",
    "curl",
    "ssh",
    "sudo",
    "apt",
    "pacman",
    "pip",
    "npm",
    "cargo",
    "use",
    "invoke",
    "call",
];

/// Route a user request.
pub fn route(input: &str) -> Route {
    let raw = input.trim();
    if raw.is_empty() {
        return Route::Direct;
    }

    // 0. "remember that X" and `/remember X`: the owner's own words, stored
    //    as typed after a card. No model shapes them, so they may be kept
    //    even after a web page was read (spec, 8b).
    if let Some(fact) = remember_request(raw) {
        return Route::Tool {
            name: "memory.remember".to_string(),
            args: json!({ "fact": fact }),
        };
    }

    // 1. Explicit slash commands.
    if let Some(rest) = raw.strip_prefix('/') {
        if let Some(r) = route_command(rest) {
            return r;
        }
    }

    let lower = raw.to_lowercase();

    // 2. An explicit command; "run outside the sandbox: X" is the owner's
    //    own way out of the sandbox, and still asks.
    if let Some(cmd) = outside_command(raw) {
        // "run outside the sandbox: what is taking space?" is a task, not a
        // command: the model works out the command, and running it outside
        // the sandbox still asks.
        if reads_like_a_sentence(&cmd) {
            return Route::Model;
        }
        return Route::Tool {
            name: "shell.run".to_string(),
            args: json!({ "command": cmd, "outside_sandbox": true }),
        };
    }
    if let Some(cmd) = explicit_command(raw) {
        return Route::Tool {
            name: "shell.run".to_string(),
            args: json!({ "command": cmd }),
        };
    }

    // 2a. A request for instructions or an explanation. "how do I list files
    //     in python" wants an explanation; listing the current directory
    //     answered a question nobody asked. After explicit commands, so
    //     "run ..." still runs.
    if asks_how_to(&lower) {
        return Route::Direct;
    }

    // 2b. "Undo that": the owner's command (`jarvis undo`), answered without
    //     a model - one offered file tools could only rewrite the file from
    //     what it remembers.
    if asks_to_undo(&lower) {
        return Route::Direct;
    }

    // 2c. "Run" in a sentence that did not name a command: the model works
    //     out what it refers to, with the shell offered and its prompt asked.
    if words(&lower).iter().any(|w| w == "run" || w == "execute") {
        return Route::Model;
    }

    // 2d. Fetch/web requests - route to MCP fetch if available
    if let Some(url) = extract_url(raw) {
        if lower.contains("fetch")
            || lower.contains("get ")
            || lower.contains("download")
            || lower.starts_with("curl")
        {
            return Route::Tool {
                name: "mcp.fetch.fetch".to_string(),
                args: json!({ "url": url }),
            };
        }
    }

    // 3. A search. Checked before the path rule because "search for X in
    //    /some/dir" mentions a path that must become the search root, not the
    //    thing to list.
    if let Some(request) = parse_search(raw) {
        if looks_like_a_search(&lower, raw) {
            return Route::Tool {
                name: "filesystem.search".to_string(),
                args: request.to_args(),
            };
        }
    }

    // 4. A question about one path's size or metadata. Also before the path
    //    rule: "how big is /var/log" is not a request to list it.
    if let Some(r) = route_stat(raw, &lower) {
        return r;
    }

    // 5. A path was mentioned. This is checked before the system-info rules
    //    because a path such as /etc/hostname contains the word "hostname".
    //    Only for reading: a request to change the path goes to the model,
    //    whose write tools ask first. Answering "delete /tmp/old.log" with a
    //    listing of /tmp reads as if the request had been handled.
    if let Some(path) = first_path(raw, &lower) {
        // Nor when reading it is not all that was asked: "summarize /x" or
        //  "install what /x describes" answered with a listing or a dump
        //  answers a question nobody asked.
        if wants_change(&lower) || !plainly_about(&path, raw, &lower) {
            return Route::Model;
        }
        return Route::Tool {
            name: path_tool(&path, &lower).to_string(),
            args: json!({ "path": path }),
        };
    }

    // 6. System information.
    if is_system_info(&strip_paths(&lower)) {
        return Route::Tool {
            name: "system.info".to_string(),
            args: json!({}),
        };
    }

    // 7. Questions about running processes and what is using the machine.
    if let Some(r) = route_processes(&lower) {
        return r;
    }

    // 8. An application was named.
    if let Some(app) = app_after(raw) {
        return Route::Tool {
            name: "shell.run".to_string(),
            // A GUI app needs a writable profile and usually the network.
            args: json!({ "command": app, "background": true, "outside_sandbox": true }),
        };
    }

    // 9. "list the files" with no path.
    if mentions_listing(&lower) && mentions_files(&lower) {
        return Route::Tool {
            name: "filesystem.list_dir".to_string(),
            args: json!({ "path": "." }),
        };
    }

    // 10. A request that needs the outside world: a web lookup or an
    //     external fact. This is deliberately domain-level - "this needs a
    //     source" - rather than a list of websites. The planner offers the
    //     web tools and the model decides which to call.
    if needs_web(raw) || needs_source(raw) {
        return Route::Model;
    }

    // 11. Looks like a machine action the router cannot pin down, or MCP usage.
    //     "What is using space on this machine" is answered with `du`.
    if lower.contains("mcp.") || has_action_word(&lower) || about_disk_space(&lower) {
        return Route::Model;
    }

    // 12. A lasting fact about the owner: the model may propose keeping it
    //     (the planner offers `memory.remember`); whether it is worth
    //     keeping is the model's judgement, and the owner's yes.
    if lasting_statement(raw) {
        return Route::Model;
    }

    // 13. Conversation.
    Route::Direct
}

/// Openings of a statement of a lasting fact about the owner, as words.
const LASTING: &[&str] = &[
    "my name is",
    "call me",
    "i drive a",
    "i drive an",
    "i live in",
    "i'm moving to",
    "i am moving to",
    "i moved to",
    "i prefer",
    "i work as",
    "i work at",
    "i'm allergic",
    "i am allergic",
    "my birthday is",
];

/// "call me back" is not a name.
const NOT_A_NAME: &[&str] = &[
    "back", "later", "tomorrow", "tonight", "when", "at", "if", "in", "on", "after", "before",
    "again", "now", "soon",
];

/// What "I have a ..." is a lasting fact about: pets, vehicles, family.
const KEPT_THINGS: &[&str] = &[
    "cat",
    "cats",
    "dog",
    "dogs",
    "kitten",
    "kittens",
    "puppy",
    "puppies",
    "parrot",
    "parrots",
    "rabbit",
    "rabbits",
    "hamster",
    "hamsters",
    "car",
    "cars",
    "bike",
    "bikes",
    "motorbike",
    "motorcycle",
    "son",
    "sons",
    "daughter",
    "daughters",
    "kid",
    "kids",
    "child",
    "children",
    "baby",
    "brother",
    "brothers",
    "sister",
    "sisters",
];

const QUESTION_OPENERS: &[&str] = &[
    "what", "who", "where", "when", "why", "how", "which", "do", "does", "did", "is", "are", "can",
    "could", "would", "should", "will", "am",
];

/// Does the owner state a lasting fact about themselves ("my name is Ada",
/// "I drive a grey Corolla")? Only a trigger: it offers the model a way to
/// propose keeping it. Not questions, not one-off events ("I drive to work
/// at 9", "I'm moving the meeting"), and not "remember that ..." (the
/// owner's own route).
pub fn lasting_statement(input: &str) -> bool {
    let raw = input.trim();
    if raw.ends_with('?') || remember_request(raw).is_some() {
        return false;
    }
    let w = words(&raw.replace('\u{2019}', "'"));
    if w.first()
        .is_some_and(|f| QUESTION_OPENERS.contains(&f.as_str()))
    {
        return false;
    }
    let at = |i: usize, phrase: &[&str]| {
        phrase
            .iter()
            .enumerate()
            .all(|(k, p)| w.get(i + k).is_some_and(|x| x == p))
    };
    for i in 0..w.len() {
        for phrase in LASTING {
            let parts: Vec<&str> = phrase.split(' ').collect();
            if !at(i, &parts) {
                continue;
            }
            if *phrase == "call me" {
                match w.get(i + 2) {
                    Some(next) if !NOT_A_NAME.contains(&next.as_str()) => return true,
                    _ => continue,
                }
            }
            return true;
        }
        if at(i, &["i", "have"])
            && w.iter()
                .skip(i + 2)
                .take(3)
                .any(|x| KEPT_THINGS.contains(&x.as_str()))
        {
            return true;
        }
    }
    false
}

/// `s` without `prefix`, ignoring ASCII case.
fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &s[prefix.len()..])
}

/// What "remember that ..." can point at rather than state: "remember that
/// song from the 90s" wants an answer, not a card.
const POINTED_AT: &[&str] = &[
    "album",
    "app",
    "article",
    "bar",
    "book",
    "cafe",
    "conversation",
    "day",
    "email",
    "episode",
    "film",
    "game",
    "girl",
    "guy",
    "joke",
    "man",
    "meme",
    "moment",
    "movie",
    "night",
    "one",
    "paper",
    "person",
    "photo",
    "picture",
    "place",
    "post",
    "recipe",
    "restaurant",
    "scene",
    "series",
    "show",
    "song",
    "story",
    "thing",
    "time",
    "trip",
    "video",
    "website",
    "woman",
    "year",
];

/// What follows the noun when "that" points at it.
const POINTING: &[&str] = &[
    "about", "at", "by", "from", "he", "i", "in", "on", "she", "that", "they", "we", "when",
    "where", "which", "who", "with", "you",
];

/// Words that begin a statement: "remember that my place in the queue is 3".
const STATING: &[&str] = &[
    "a", "all", "an", "any", "each", "every", "her", "his", "i", "it", "its", "my", "no", "our",
    "the", "their", "there", "these", "this", "those", "we", "you", "your",
];

/// Whether `after` ("song from the 90s ...") names a thing rather than says
/// something about it ("movie night is on Fridays"). Unsure is a statement:
/// a card too many costs a key, a fact not kept is lost.
fn points_at(after: &str) -> bool {
    let w = words(after);
    let named = |i: usize| {
        w.get(i).is_some_and(|x| POINTED_AT.contains(&x.as_str()))
            && w.get(i + 1)
                .is_none_or(|next| POINTING.contains(&next.as_str()))
    };
    named(0)
        || (named(1)
            && w.first()
                .is_some_and(|first| !STATING.contains(&first.as_str())))
}

/// The fact in "remember that X", "please remember X" or `/remember X`, as
/// typed: trimmed, without a closing "." or "!". Not "remember to ..."
/// (a reminder), "remember that song ..." or a question.
pub fn remember_request(input: &str) -> Option<String> {
    let raw = input.trim();
    let fact = if let Some(rest) = raw.strip_prefix("/remember") {
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            return None;
        }
        rest
    } else {
        let mut rest = raw;
        if let Some(r) = strip_prefix_ci(rest, "jarvis") {
            rest = r.trim_start_matches([',', ':']).trim_start();
        }
        let asked = strip_prefix_ci(rest, "please ");
        rest = asked.unwrap_or(rest).trim_start();
        rest = strip_prefix_ci(rest, "remember")?;
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        let rest = rest.trim_start();
        match strip_prefix_ci(rest, "that ") {
            Some(after) if points_at(after) => return None,
            Some(after) => after,
            None if asked.is_some() && strip_prefix_ci(rest, "to ").is_none() => rest,
            None => return None,
        }
    };
    let fact = fact.trim().trim_end_matches(['.', '!']).trim_end();
    if fact.is_empty() || fact.ends_with('?') {
        return None;
    }
    Some(fact.to_string())
}

/// Words that suggest the answer must come from the web rather than from
/// the model's weights.
const WEB_WORDS: &[&str] = &[
    "url",
    "website",
    "webpage",
    "web",
    "internet",
    "online",
    "fetch",
    "download",
    "wikipedia",
    "browse",
    "google",
    "news",
    "latest",
    "weather",
    "price",
    "stock",
    "headline",
    "headlines",
];

/// Does the request ask for something that must come from the web?
///
/// Shared by the router (which sends it to the model) and the planner (which
/// offers the web tools), so the two cannot disagree.
pub fn needs_web(input: &str) -> bool {
    let lower = input.to_lowercase();
    if lower.contains("http://") || lower.contains("https://") {
        return true;
    }
    let tokens = words(&lower);
    WEB_WORDS.iter().any(|w| tokens.iter().any(|t| t == w))
        || lower.contains("web page")
        || lower.contains("look up")
        || lower.contains("search the web")
}

/// Years at or after this depend on facts newer than the model's weights, so
/// the answer needs a retrieved source.
const RECENT_YEAR: u32 = 2024;

/// Phrases that ask about the *current* state of the world rather than about
/// a stable fact. These are structural (recency, live status) rather than
/// topic names: naming individual subjects does not scale, and every new one
/// used to mean another router edit.
const RECENCY_PHRASES: &[&str] = &[
    "as of",
    "this year",
    "last year",
    "right now",
    "at the moment",
    "so far",
    "to date",
    "up to date",
    "most recent",
    "current version",
    "current price",
    "who won",
    "been solved",
    "is solved",
    "are solved",
];

/// Does the request ask for an external fact that needs a source?
///
/// "Who won the 2026 prize" and "has it been solved yet" both need one,
/// whatever the prize or the problem is. That is why the rule is about
/// recency and live status instead of a list of subjects.
pub fn needs_source(input: &str) -> bool {
    let lower = input.to_lowercase();
    // "What is using space on this machine right now" is about here, not
    // the world: no web page knows the answer.
    if about_this_machine(&lower) {
        return false;
    }
    if has_recent_year(&lower) {
        return true;
    }
    RECENCY_PHRASES.iter().any(|phrase| lower.contains(phrase))
}

/// "What is using space", "free disk space", "taking up storage": a
/// question `du` and `df` answer. Not outer space.
pub fn about_disk_space(lower: &str) -> bool {
    let tokens = words(lower);
    let has = |w: &str| tokens.iter().any(|t| t == w);
    has("storage")
        || lower.contains("disk usage")
        || (has("space")
            && [
                "disk",
                "drive",
                "using",
                "used",
                "free",
                "taking",
                "machine",
                "computer",
                "laptop",
                "folder",
                "folders",
                "files",
                "partition",
            ]
            .iter()
            .any(|w| has(w)))
}

/// Does the request ask about this computer rather than the world?
fn about_this_machine(lower: &str) -> bool {
    [
        "this machine",
        "my machine",
        "this computer",
        "my computer",
        "this laptop",
        "my laptop",
        "this pc",
        "my pc",
        "this system",
        "my system",
        "my disk",
        "my drive",
    ]
    .iter()
    .any(|p| lower.contains(p))
}

/// Does the text contain a year at or after [`RECENT_YEAR`]?
fn has_recent_year(input: &str) -> bool {
    let bytes = input.as_bytes();
    let mut index = 0;
    while index + 4 <= bytes.len() {
        let window = &bytes[index..index + 4];
        if window.iter().all(u8::is_ascii_digit) {
            // Reject a longer digit run: "12026" is not a year.
            let before = index.checked_sub(1).map(|i| bytes[i]).unwrap_or(b' ');
            let after = bytes.get(index + 4).copied().unwrap_or(b' ');
            let standalone = !before.is_ascii_digit() && !after.is_ascii_digit();
            if standalone {
                if let Ok(year) = input[index..index + 4].parse::<u32>() {
                    if (RECENT_YEAR..=2100).contains(&year) {
                        return true;
                    }
                }
            }
        }
        index += 1;
    }
    false
}

/// Handle `/list`, `/read`, `/run`, `/info`, `/ls`, `/cat`, `/find`, `/stat`.
fn route_command(rest: &str) -> Option<Route> {
    let mut parts = rest.splitn(2, char::is_whitespace);
    let verb = parts.next()?.trim().to_lowercase();
    let arg = parts.next().unwrap_or("").trim().to_string();

    // `/find` and `/stat` need the whole remainder, not just one argument.
    match verb.as_str() {
        "find" | "search" | "grep" => {
            let full = rest.trim();
            let request = parse_search(full)?;
            return Some(Route::Tool {
                name: "filesystem.search".to_string(),
                args: request.to_args(),
            });
        }
        "stat" => {
            return Some(Route::Tool {
                name: "filesystem.stat".to_string(),
                args: json!({ "path": if arg.is_empty() { "." } else { &arg } }),
            });
        }
        _ => {}
    }

    let tool = match verb.as_str() {
        "list" | "ls" => "filesystem.list_dir",
        "read" | "cat" => "filesystem.read",
        "run" | "sh" | "shell" => "shell.run",
        "info" | "system" => "system.info",
        "processes" | "ps" | "top" => "process.list",
        _ => return None,
    };

    let args = match tool {
        "filesystem.list_dir" => json!({ "path": if arg.is_empty() { "." } else { &arg } }),
        "filesystem.read" => json!({ "path": arg }),
        "shell.run" => json!({ "command": arg }),
        _ => json!({}),
    };

    Some(Route::Tool {
        name: tool.to_string(),
        args,
    })
}

/// Whether the request to search looks like it is about files at all.
///
/// Without this, "find me a joke" would be routed into a filesystem search.
/// The verb alone is not enough evidence of intent.
fn looks_like_a_search(lower: &str, raw: &str) -> bool {
    mentions_files(lower)
        || lower.contains("contain")
        || lower.contains("grep")
        || lower.contains("inside")
        || lower.contains("search")
        || first_path(raw, lower).is_some()
        || raw.split_whitespace().any(|t| {
            // "now?" ends a question; "file?.txt" is a pattern.
            let t = t.trim_end_matches(['?', '.', ',', '!', ':', ';']);
            t.contains('*') || t.contains('?')
        })
}

/// Whether a search should match file names or file contents.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SearchMode {
    Name,
    Content,
}

/// A parsed search request.
struct SearchRequest {
    query: String,
    root: String,
    mode: SearchMode,
}

impl SearchRequest {
    fn to_args(&self) -> Value {
        let mut args = json!({
            "path": expand_tilde(&self.root),
        });
        match self.mode {
            SearchMode::Name => args["name"] = json!(self.query),
            SearchMode::Content => args["content"] = json!(self.query),
        }
        args
    }
}

/// Words that carry no information in a search query.
const SEARCH_FILLER: &[&str] = &[
    "for", "the", "a", "an", "all", "any", "some", "me", "please", "my", "files", "file",
    "folders", "folder", "text", "string", "lines", "line", "matches", "match", "that", "which",
    "whose",
];

/// Parse `find files containing X in <dir>` and its relatives.
///
/// This is a deliberately small vocabulary, not a natural-language parser.
/// It handles the phrasings a person actually types for this task and
/// returns `None` for everything else, which sends the request down the
/// normal fallback path instead of guessing.
fn parse_search(raw: &str) -> Option<SearchRequest> {
    let tokens: Vec<&str> = raw.split_whitespace().collect();
    let (verb_index, verb) = tokens.iter().enumerate().find_map(|(i, t)| {
        let w = clean_word(t);
        if matches!(
            w.as_str(),
            "find" | "search" | "grep" | "locate" | "contain"
        ) {
            Some((i, w))
        } else {
            None
        }
    })?;

    // "find out", "find it out": an idiom for working something out.
    if verb == "find" {
        let next: Vec<String> = tokens[verb_index + 1..]
            .iter()
            .take(2)
            .map(|t| clean_word(t))
            .collect();
        let out = next.first().is_some_and(|w| w == "out")
            || (next.len() == 2
                && ["it", "that", "this"].contains(&next[0].as_str())
                && next[1] == "out");
        if out {
            return None;
        }
    }

    let mut mode = match verb.as_str() {
        "grep" | "contain" => Some(SearchMode::Content),
        _ => None,
    };

    // Split at an "in"/"inside" that introduces the directory to search.
    let mut root: Option<String> = None;
    let mut query_end = tokens.len();
    for j in (verb_index + 1)..tokens.len() {
        let w = clean_word(tokens[j]);
        if (w == "in" || w == "inside") && j + 1 < tokens.len() {
            root = Some(tokens[j + 1..].join(" "));
            query_end = j;
            break;
        }
    }

    let mut query_tokens: Vec<String> = tokens[verb_index + 1..query_end]
        .iter()
        .map(|s| s.to_string())
        .collect();

    // "find files in /tmp named *.rs": the qualifier follows the root.
    if let Some(root_text) = root.clone() {
        let root_parts: Vec<String> = root_text.split_whitespace().map(String::from).collect();
        if let Some(k) = root_parts.iter().position(|t| {
            matches!(
                clean_word(t).as_str(),
                "named" | "called" | "matching" | "containing" | "contains" | "with"
            )
        }) {
            mode = Some(match clean_word(&root_parts[k]).as_str() {
                "containing" | "contains" | "with" => SearchMode::Content,
                _ => SearchMode::Name,
            });
            query_tokens = root_parts[k + 1..].to_vec();
            root = Some(root_parts[..k].join(" "));
        }
    }

    // Strip filler and pick up qualifiers that sit before the root.
    let mut kept: Vec<String> = Vec::new();
    for token in &query_tokens {
        match clean_word(token).as_str() {
            "named" | "called" | "matching" => mode = Some(SearchMode::Name),
            "containing" | "contains" | "with" => mode = Some(SearchMode::Content),
            other if SEARCH_FILLER.contains(&other) => {}
            _ => kept.push(token.clone()),
        }
    }

    let query = kept
        .join(" ")
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '`'))
        .trim_end_matches(['.', '!', '?', ',', ';'])
        .trim()
        .to_string();
    if query.is_empty() {
        return None;
    }

    let root = root
        .map(|r| {
            r.trim()
                .trim_matches(|c| matches!(c, '"' | '\'' | '`'))
                .to_string()
        })
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| ".".to_string());

    let mode = mode.unwrap_or_else(|| {
        if query.contains('*') || query.contains('?') || looks_like_a_filename(&query) {
            SearchMode::Name
        } else {
            // A bare word is far more likely to be text to find than a file
            // called "TODO".
            SearchMode::Content
        }
    });

    Some(SearchRequest { query, root, mode })
}

/// Does this token read like a file name rather than a word to search for?
fn looks_like_a_filename(query: &str) -> bool {
    if query.chars().any(char::is_whitespace) {
        return false;
    }
    match query.rfind('.') {
        None | Some(0) => false,
        Some(_) => true,
    }
}

/// Route "how big is /x", "size of /x", "stat /x".
fn route_stat(raw: &str, lower: &str) -> Option<Route> {
    let wants_metadata = lower.contains("how big")
        || lower.contains("how large")
        || lower.contains("size of")
        || lower.contains("file info")
        || lower.contains("file details")
        || lower.starts_with("stat ")
        || lower.contains("permissions of")
        || lower.contains("modified");
    if !wants_metadata {
        return None;
    }
    let path = first_path(raw, lower)?;
    Some(Route::Tool {
        name: "filesystem.stat".to_string(),
        args: json!({ "path": path }),
    })
}

/// Route "what processes are running" and "what is using my cpu".
fn route_processes(lower: &str) -> Option<Route> {
    let tokens = words(lower);
    // Word-level matching, not substring: "because" contains "use", and a
    // sentence that happens to include that must not become a process list.
    let consuming = tokens.iter().any(|w| {
        matches!(
            w.as_str(),
            "using" | "use" | "uses" | "consuming" | "hogging"
        )
    });
    let resource = tokens
        .iter()
        .any(|w| matches!(w.as_str(), "cpu" | "ram" | "memory" | "processor"));

    let wants = lower.contains("process")
        || (consuming && resource)
        || lower.contains("cpu usage")
        || lower.contains("memory usage")
        || lower.contains("ram usage");
    if !wants {
        return None;
    }

    // "top 5 processes" asks for a count. Anything else gets the default.
    let mut args = json!({});
    if lower.contains("top") || lower.contains("first") {
        if let Some(n) = tokens.iter().find_map(|w| w.parse::<u64>().ok()) {
            args["limit"] = json!(n.clamp(1, 100));
        }
    }

    Some(Route::Tool {
        name: "process.list".to_string(),
        args,
    })
}

/// Is this a request for machine specs?
fn is_system_info(lower: &str) -> bool {
    if SYSTEM_INFO_PHRASES.iter().any(|p| lower.contains(p)) {
        return true;
    }
    // "how much RAM does this machine have", "how many cores": the size of
    // the machine. "how much memory is chrome using" asks about live usage
    // and is left to the process rule.
    let tokens = words(lower);
    let has = |w: &str| tokens.iter().any(|t| t == w);
    let capacity = (lower.contains("how much") && (has("ram") || has("memory")))
        || (lower.contains("how many") && (has("cores") || has("cpus") || has("threads")));
    let usage = [
        "using",
        "use",
        "uses",
        "used",
        "consuming",
        "free",
        "available",
    ]
    .iter()
    .any(|w| has(w));
    if capacity && !usage {
        return true;
    }
    // A bare "os" token, but not "osx" inside another word.
    has("os")
}

/// Remove path-like tokens so they cannot trip the system-info phrases
/// (a path such as `/etc/hostname` contains the word "hostname").
fn strip_paths(lower: &str) -> String {
    lower
        .split_whitespace()
        .filter(|t| {
            let t = t.trim_matches(|c: char| {
                matches!(
                    c,
                    '"' | '\'' | '`' | ',' | ';' | '?' | '!' | ')' | '(' | '[' | ']'
                )
            });
            !(t.starts_with('/')
                || t.starts_with("~/")
                || t.starts_with("./")
                || t.starts_with("../"))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The command following a verb such as `run`.
fn command_after(raw: &str, verbs: &[&str]) -> Option<String> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    for (i, w) in parts.iter().enumerate() {
        let lw = clean_word(w);
        if verbs.contains(&lw.as_str()) {
            let rest = parts[i + 1..].join(" ");
            let rest = rest
                .trim()
                .trim_end_matches(['.', '!', '?', ';'])
                .trim()
                .to_string();
            if !rest.is_empty() {
                return Some(rest);
            }
        }
    }
    None
}

/// The application following a verb such as `open`.
fn app_after(raw: &str) -> Option<String> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    for (i, w) in parts.iter().enumerate() {
        let lw = clean_word(w);
        if lw == "open" || lw == "launch" || lw == "start" {
            let mut app: Vec<String> = Vec::new();
            for t in &parts[i + 1..] {
                let lt = clean_word(t);
                if lt.is_empty() {
                    continue;
                }
                if APP_ARTICLES.contains(&lt.as_str()) {
                    // A determiner before the name is fine: "open the firefox".
                    if !app.is_empty() {
                        break;
                    }
                    continue;
                }
                if APP_STOPWORDS.contains(&lt.as_str()) {
                    // A function word straight after the verb means this is
                    // not an app launch at all ("open at all", "open the file").
                    if app.is_empty() {
                        return None;
                    }
                    break;
                }
                app.push(lt);
                if app.len() >= 2 {
                    break;
                }
            }
            if !app.is_empty() {
                return Some(app.join(" "));
            }
        }
    }
    None
}

/// The first path-like token in the request.
fn first_path(raw: &str, lower: &str) -> Option<String> {
    for token in raw.split_whitespace() {
        let t = token.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | ',' | ';' | '?' | '!' | ')' | '(' | '[' | ']'
            )
        });
        let t = t.trim_end_matches('.');
        if (t.starts_with('/')
            || t.starts_with("~/")
            || t.starts_with("./")
            || t.starts_with("../"))
            && (t.len() > 1 || t == "/")
        {
            return Some(t.to_string());
        }
    }
    // "my home directory" -> ~
    if lower.contains("home directory") || lower.contains("home folder") {
        return Some("~".to_string());
    }
    None
}

/// Should this path be listed or read?
fn path_tool(path: &str, lower: &str) -> &'static str {
    let expanded = expand_tilde(path);
    if is_directory(&expanded) {
        return "filesystem.list_dir";
    }
    if Path::new(&expanded).exists() {
        return "filesystem.read";
    }
    // Unknown path: fall back on the wording.
    if mentions_reading(lower) && !mentions_listing(lower) {
        "filesystem.read"
    } else {
        "filesystem.list_dir"
    }
}

/// Does the wording suggest listing a directory?
fn mentions_listing(lower: &str) -> bool {
    words(lower)
        .iter()
        .any(|w| LISTING_WORDS.contains(&w.as_str()))
        || lower.contains("what files")
        || lower.contains("show me the files")
}

/// Does the wording suggest reading a file?
fn mentions_reading(lower: &str) -> bool {
    words(lower)
        .iter()
        .any(|w| READING_WORDS.contains(&w.as_str()))
        || lower.contains("what's in")
        || lower.contains("whats in")
        || lower.contains("show me the file")
}

/// Does the wording mention files at all?
fn mentions_files(lower: &str) -> bool {
    lower.contains("file") || lower.contains("folder") || lower.contains("director")
}

/// Does the request look like it wants something done on the machine?
/// Verbs that ask for something on disk to change, and the commands that do
/// it: "what would rm -rf /x do" is a question for the model, not a listing
/// of /x. Whole words only, so a path such as `/tmp/created` does not count.
const CHANGE_WORDS: &[&str] = &[
    "create",
    "write",
    "edit",
    "append",
    "delete",
    "remove",
    "rename",
    "move",
    "copy",
    "overwrite",
    "touch",
    "mkdir",
    "save",
    "modify",
    "replace",
    "insert",
    "clean",
    "wipe",
    "erase",
    "purge",
    "shred",
    "rm",
    "mv",
    "cp",
    "chmod",
    "chown",
];

/// The command in "run ls -la" or "please run ls -la": the verb starts the
/// request and a command follows. Anywhere else "run" is part of a sentence:
/// "... and run it" ran the command `it`, "how do i run docker" ran `docker`.
/// What it refers to is for the model to work out.
fn explicit_command(raw: &str) -> Option<String> {
    let rest = strip_openers(raw);
    let first = rest.split_whitespace().next()?;
    if !["run", "execute", "eval"].contains(&clean_word(first).as_str()) {
        return None;
    }
    let command = command_after(rest, &[clean_word(first).as_str()])?;
    let next = clean_word(command.split_whitespace().next()?);
    // "run it", "run the tests": a reference to something, not a command.
    const REFERENCES: &[&str] = &[
        "it", "this", "that", "these", "those", "them", "the", "a", "an", "my", "your", "our",
        "what", "whatever", "all", "any", "some",
    ];
    (!REFERENCES.contains(&next.as_str())).then_some(command)
}

/// "run outside the sandbox: <command>" - the command, if that is what
/// was asked.
fn outside_command(raw: &str) -> Option<String> {
    const PHRASE: &str = "run outside the sandbox";
    let rest = strip_openers(raw);
    if !rest.to_lowercase().starts_with(PHRASE) {
        return None;
    }
    let command = rest.get(PHRASE.len()..)?.trim_start_matches(':').trim();
    (!command.is_empty()).then(|| command.to_string())
}

/// A request in words rather than a command line.
fn reads_like_a_sentence(text: &str) -> bool {
    const STARTS: &[&str] = &[
        "what", "whats", "how", "why", "which", "who", "where", "when", "is", "are", "can",
        "could", "would", "should", "do", "does", "tell", "explain", "show", "list", "help",
        "give", "please", "check", "figure", "work",
    ];
    if text.contains('?') {
        return true;
    }
    let mut tokens = text.split_whitespace().map(clean_word);
    let first = tokens.next().unwrap_or_default();
    // `find` is a command too: only "find out" is a sentence.
    STARTS.contains(&first.as_str()) || (first == "find" && tokens.next().as_deref() == Some("out"))
}

/// Polite openers removed from the start of a request.
fn strip_openers(raw: &str) -> &str {
    let mut rest = raw.trim();
    for opener in [
        "please ",
        "can you ",
        "could you ",
        "would you ",
        "jarvis, ",
        "jarvis ",
    ] {
        if rest.to_lowercase().starts_with(opener) {
            rest = rest.get(opener.len()..).unwrap_or(rest).trim_start();
        }
    }
    rest
}

/// Is reading or listing `path` all that was asked? The path alone, or a
/// word for reading or listing it, with no second thing to do.
fn plainly_about(path: &str, raw: &str, lower: &str) -> bool {
    if raw.trim() == path {
        return true;
    }
    let words_of = words(lower);
    let second_thing = words_of.iter().any(|w| w == "and" || w == "then");
    let says_so = mentions_reading(lower)
        || mentions_listing(lower)
        || words_of
            .iter()
            .any(|w| ["show", "open", "contain", "contains"].contains(&w.as_str()));
    says_so && !second_thing
}

/// A request for Jarvis to undo its own change: "undo that", "please undo
/// the last change". Undoing something else ("undo the last git commit") is
/// an ordinary request.
pub fn asks_to_undo(input: &str) -> bool {
    let mut rest = input.trim().to_lowercase();
    for opener in [
        "please ",
        "can you ",
        "could you ",
        "would you ",
        "jarvis, ",
        "jarvis ",
    ] {
        if let Some(r) = rest.strip_prefix(opener) {
            rest = r.trim_start().to_string();
        }
    }
    let rest = rest.trim_end_matches(['?', '.', '!']).trim();
    let is_undo = rest == "undo" || rest.starts_with("undo ");
    let other_tool = ["git", "commit", "merge", "rebase", "vim", "editor"]
        .iter()
        .any(|w| rest.split_whitespace().any(|x| x == *w));
    is_undo && !other_tool
}

/// "how do I ...", "how to ...", "what would rm -rf /x do": a question about
/// doing something, not a request to do it. "how big" and "how many" ask
/// about the machine, and "what does /etc/hostname contain" asks to read a
/// file, so neither is included.
fn asks_how_to(lower: &str) -> bool {
    let effect = ["what does ", "what would ", "what will "]
        .iter()
        .any(|o| lower.starts_with(o))
        && lower
            .trim_end_matches(['?', '.', '!', ' '])
            .ends_with(" do");
    if effect {
        return true;
    }
    const OPENERS: &[&str] = &[
        "how do i ",
        "how can i ",
        "how should i ",
        "how would i ",
        "how do you ",
        "how does one ",
        "how to ",
    ];
    OPENERS.iter().any(|o| lower.starts_with(o))
}

/// Any regular form of a change verb counts: "removing", "deleted".
///
/// This errs towards the model. A false positive ("list my saved games in
/// /x") costs a slower model turn that still has the read tools; a miss
/// answers a destructive request with a directory listing.
fn wants_change(lower: &str) -> bool {
    words(lower)
        .iter()
        .any(|w| CHANGE_WORDS.iter().any(|verb| is_form_of(w, verb)))
}

fn is_form_of(word: &str, verb: &str) -> bool {
    let suffix_of = |stem: &str, suffixes: &[&str]| {
        word.strip_prefix(stem)
            .is_some_and(|rest| suffixes.contains(&rest))
    };
    // "remove" -> "removing", "removed"; "edit" -> "editing", "edited".
    let stem = verb.strip_suffix('e').unwrap_or(verb);
    word == verb || suffix_of(verb, &["s", "es", "ing", "ed"]) || suffix_of(stem, &["ing", "ed"])
}

fn has_action_word(lower: &str) -> bool {
    words(lower)
        .iter()
        .any(|w| ACTION_WORDS.contains(&w.as_str()))
}

/// Split into lowercase word tokens.
fn words(s: &str) -> Vec<String> {
    s.split_whitespace()
        .map(clean_word)
        .filter(|w| !w.is_empty())
        .collect()
}

/// Lowercase a token and strip surrounding punctuation.
fn clean_word(w: &str) -> String {
    w.trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase()
}

/// Expand a leading `~`.
pub fn expand_tilde(path: &str) -> String {
    if path == "~" {
        return home_dir().to_string_lossy().to_string();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home_dir().join(rest).to_string_lossy().to_string();
    }
    path.to_string()
}

/// Extract a URL from the text
fn extract_url(raw: &str) -> Option<String> {
    for token in raw.split_whitespace() {
        // Quotes, commas and brackets around a URL are sentence punctuation,
        // not part of the address. Parentheses are different: Wikipedia
        // article URLs end in one (`Rust_(programming_language)`), so a
        // trailing `)` is only punctuation when it has no matching `(`.
        let mut candidate = token.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | ',' | ';' | '?' | '!' | '[' | ']' | '>' | '<'
            )
        });
        // A URL wrapped by the sentence: `(https://example.com/page)`.
        if candidate.starts_with("(http") && candidate.ends_with(')') {
            candidate = &candidate[1..candidate.len() - 1];
        }
        while candidate.ends_with(')')
            && candidate.matches(')').count() > candidate.matches('(').count()
        {
            candidate = &candidate[..candidate.len() - 1];
        }
        if candidate.starts_with("http://") || candidate.starts_with("https://") {
            return Some(candidate.to_string());
        }
    }
    None
}

/// The user's home directory.
fn home_dir() -> std::path::PathBuf {
    dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// Is this an existing directory?
fn is_directory(path: &str) -> bool {
    Path::new(path).is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_requests_are_jarviss_own_undo_only() {
        for yes in [
            "undo",
            "undo that",
            "Please undo the last change.",
            "can you undo what you just did?",
            "jarvis, undo it",
        ] {
            assert!(asks_to_undo(yes), "{}", yes);
        }
        for no in [
            "undo the last git commit",
            "how do I undo in vim",
            "what does undo do",
            "write undo.md",
            "the undo button is broken",
        ] {
            assert!(!asks_to_undo(no), "{}", no);
        }
    }

    fn tool_of(r: &Route) -> Option<(&str, Value)> {
        match r {
            Route::Tool { name, args } => Some((name.as_str(), args.clone())),
            _ => None,
        }
    }

    #[test]
    fn a_url_with_parentheses_is_not_truncated() {
        let r = route("fetch https://en.wikipedia.org/wiki/Rust_(programming_language)");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "mcp.fetch.fetch");
        assert_eq!(
            args["url"],
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
    }

    #[test]
    fn a_url_wrapped_in_parentheses_loses_the_wrapping() {
        let r = route("fetch (https://example.com/page)");
        let (_, args) = tool_of(&r).unwrap();
        assert_eq!(args["url"], "https://example.com/page");
    }

    #[test]
    fn identity_is_direct() {
        assert_eq!(route("Who are you?"), Route::Direct);
        assert_eq!(route("what is 2+2"), Route::Direct);
        assert_eq!(route("tell me a joke"), Route::Direct);
        assert_eq!(route("hello there"), Route::Direct);
    }

    #[test]
    fn lists_a_directory() {
        let r = route("list contents of /tmp");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.list_dir");
        assert_eq!(args["path"], "/tmp");
    }

    #[test]
    fn reads_a_file() {
        let r = route("read /etc/hostname");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.read");
        assert_eq!(args["path"], "/etc/hostname");
    }

    #[test]
    fn reads_a_file_by_wording() {
        let r = route("what is inside /etc/hostname");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.read");
        assert_eq!(args["path"], "/etc/hostname");
    }

    #[test]
    fn runs_a_command() {
        let r = route("run echo test");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "shell.run");
        assert_eq!(args["command"], "echo test");
    }

    #[test]
    fn opens_an_application_in_the_background() {
        let r = route("Can you open Firefox browser for me please?");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "shell.run");
        assert_eq!(args["command"], "firefox");
        assert_eq!(args["background"], true);
        // A GUI app needs a writable profile and usually the network.
        assert_eq!(args["outside_sandbox"], true);
    }

    #[test]
    fn runs_a_command_outside_the_sandbox_when_told_to() {
        for input in [
            "run outside the sandbox: git push",
            "please run outside the sandbox git push",
            "Run outside the sandbox: git push",
        ] {
            let r = route(input);
            let (name, args) = tool_of(&r).unwrap_or_else(|| panic!("{}: {:?}", input, r));
            assert_eq!(name, "shell.run", "{}", input);
            assert_eq!(args["command"], "git push", "{}", input);
            assert_eq!(args["outside_sandbox"], true, "{}", input);
        }
        let r = route("run echo test");
        let (_, args) = tool_of(&r).unwrap();
        assert!(args.get("outside_sandbox").is_none(), "{}", args);
    }

    #[test]
    fn opens_a_multi_word_application() {
        let r = route("Can you open opencode cli for me");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "shell.run");
        assert_eq!(args["command"], "opencode cli");
        assert_eq!(args["background"], true);
    }

    #[test]
    fn system_info_is_detected() {
        let r = route("what OS am I running on?");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "system.info");
        assert_eq!(args, json!({}));
    }

    #[test]
    fn slash_commands_work() {
        let r = route("/list /tmp");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.list_dir");
        assert_eq!(args["path"], "/tmp");

        let r = route("/read /etc/hostname");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.read");
        assert_eq!(args["path"], "/etc/hostname");

        let r = route("/run ls -la");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "shell.run");
        assert_eq!(args["command"], "ls -la");
    }

    #[test]
    fn unknown_action_falls_back_to_the_model() {
        assert_eq!(route("install docker"), Route::Model);
    }

    // ------------------------------------------------------------- searching

    #[test]
    fn finds_files_containing_text() {
        let r = route("find all files containing TODO");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.search");
        assert_eq!(args["content"], "TODO");
        assert_eq!(args["path"], ".");
        assert!(args.get("name").is_none());
    }

    #[test]
    fn finds_files_by_name() {
        let r = route("find files named *.rs");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.search");
        assert_eq!(args["name"], "*.rs");
        assert_eq!(args["path"], ".");
    }

    #[test]
    fn searches_a_specific_directory() {
        let r = route("search for router.rs in /mnt/storage/CS/jarvis");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.search");
        assert_eq!(args["path"], "/mnt/storage/CS/jarvis");
        // A dotted token reads as a file name, not as text to find.
        assert_eq!(args["name"], "router.rs");
    }

    #[test]
    fn grep_searches_contents() {
        let r = route("grep for PermissionManager in core");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.search");
        assert_eq!(args["content"], "PermissionManager");
        assert_eq!(args["path"], "core");
    }

    #[test]
    fn search_root_can_come_before_the_qualifier() {
        let r = route("find files in /tmp named *.log");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.search");
        assert_eq!(args["path"], "/tmp");
        assert_eq!(args["name"], "*.log");
    }

    #[test]
    fn a_bare_word_is_searched_in_contents() {
        // "TODO" is far more likely text to find than a file called TODO.
        let r = route("search for TODO");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.search");
        assert_eq!(args["content"], "TODO");
    }

    #[test]
    fn a_search_verb_alone_is_not_a_search() {
        // "find me a joke" has no file or text signal; it must not walk the
        // filesystem looking for the word "joke", and it is not a machine
        // action either - it is conversation.
        assert_eq!(route("find me a joke"), Route::Direct);
    }

    #[test]
    fn slash_find_works() {
        let r = route("/find *.toml in /mnt/storage/CS/jarvis");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.search");
        assert_eq!(args["path"], "/mnt/storage/CS/jarvis");
        assert_eq!(args["name"], "*.toml");
    }

    // ------------------------------------------------------------ file detail

    #[test]
    fn size_questions_use_stat() {
        let r = route("how big is /var/log");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.stat");
        assert_eq!(args["path"], "/var/log");
    }

    #[test]
    fn slash_stat_works() {
        let r = route("/stat /etc/hostname");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.stat");
        assert_eq!(args["path"], "/etc/hostname");
    }

    #[test]
    fn reading_is_not_mistaken_for_stat() {
        let r = route("read /etc/hostname");
        let (name, _) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.read");
    }

    // --------------------------------------------------------------- processes

    #[test]
    fn process_questions_list_processes() {
        let r = route("what processes are running?");
        let (name, _) = tool_of(&r).unwrap();
        assert_eq!(name, "process.list");
    }

    #[test]
    fn cpu_questions_list_processes() {
        let r = route("what's using my CPU right now?");
        let (name, _) = tool_of(&r).unwrap();
        assert_eq!(name, "process.list");
    }

    #[test]
    fn a_process_count_is_passed_through() {
        let r = route("show me the top 5 processes");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "process.list");
        assert_eq!(args["limit"], 5);
    }

    #[test]
    fn change_verbs_match_their_forms_but_not_longer_words() {
        for word in ["remove", "removing", "removed", "removes", "edits", "rm"] {
            assert!(wants_change(word), "{} should count", word);
        }
        // Same prefix, different word; and a path is not a verb.
        for word in ["removal", "copyright", "editor", "rmdir", "tmp/created"] {
            assert!(!wants_change(word), "{} should not count", word);
        }
    }

    #[test]
    fn memory_size_questions_are_not_process_questions() {
        // "how much memory does this machine have" is not "what is using
        // memory right now", and answering it with a process list would be
        // wrong.
        let r = route("how much memory does this machine have");
        assert_eq!(tool_of(&r).unwrap().0, "system.info");
    }

    #[test]
    fn open_with_a_path_reads_the_file() {
        let r = route("open /etc/hostname");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.read");
        assert_eq!(args["path"], "/etc/hostname");
    }

    #[test]
    fn a_trailing_function_word_is_not_an_app() {
        // "open at all" is not an app launch.
        assert_eq!(
            route("Are you lying, I dont see the firefox open at all?"),
            Route::Direct
        );
    }

    #[test]
    fn determiners_do_not_break_app_detection() {
        let r = route("please open the firefox browser now");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "shell.run");
        assert_eq!(args["command"], "firefox");
    }

    #[test]
    fn a_path_containing_a_system_word_is_not_system_info() {
        let r = route("read /etc/hostname");
        let (name, _) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.read");
    }

    #[test]
    fn listing_without_a_path_uses_the_current_directory() {
        let r = route("list the files here");
        let (name, args) = tool_of(&r).unwrap();
        assert_eq!(name, "filesystem.list_dir");
        assert_eq!(args["path"], ".");
    }

    // Found in real use (session fe3f7d69, 2026-11-10).

    const DISK_QUESTION: &str = "WHat is using so much space on this machine right now? Give me a detailed breakdown and a consolidated report of what is thing using most space, you can also give a category wise report as well along with it? Go ahead, find it out for me.";

    #[test]
    fn a_question_mark_ending_a_word_is_not_a_wildcard() {
        // "...right now?" made the whole question a file search for "it out".
        assert_eq!(route(DISK_QUESTION), Route::Model);
        // A real pattern still is one.
        let r = route("find file?.txt in /tmp");
        assert_eq!(tool_of(&r).unwrap().0, "filesystem.search");
    }

    #[test]
    fn find_out_is_not_a_search() {
        for input in [
            "can you find out why my build is slow?",
            "go ahead, find it out for me",
        ] {
            assert!(
                !matches!(route(input), Route::Tool { ref name, .. } if name == "filesystem.search"),
                "{}",
                input
            );
        }
    }

    #[test]
    fn a_question_about_this_machine_needs_no_web_source() {
        assert!(!needs_source(DISK_QUESTION));
        assert!(!needs_source("what is my computer doing right now?"));
        // Elsewhere "right now" still asks for a source.
        assert!(needs_source("who is leading the race right now?"));
    }

    #[test]
    fn a_sentence_after_run_outside_the_sandbox_goes_to_the_model() {
        // Real use: the whole sentence was taken as a shell command.
        for input in [
            "run outside the sandbox: what is taking so much space on my disk? Explain please.",
            "run outside the sandbox: how much space is left",
            "please run outside the sandbox: find out which folder is biggest",
        ] {
            assert_eq!(route(input), Route::Model, "{}", input);
        }
        // A literal command still runs as one.
        let (_, args) = tool_of(&route("run outside the sandbox: du -sh /mnt/storage")).unwrap();
        assert_eq!(args["command"], "du -sh /mnt/storage");
        assert_eq!(args["outside_sandbox"], true);
        // `find` is a command as well as a word.
        let (_, args) =
            tool_of(&route("run outside the sandbox: find /tmp -name '*.log'")).unwrap();
        assert_eq!(args["command"], "find /tmp -name '*.log'");
    }
}

#[cfg(test)]
mod real_use_2026_11_26 {
    #[test]
    fn the_stock_and_film_questions_need_the_web() {
        // Each of these must count as a web turn, which gets no recall from
        // other conversations.
        for q in [
            "What happened with Nvidia stock this last 2 week?",
            "can you check about AMD stock as well?",
            "and how about the Google stock?",
            "how about tesla stock",
            "Can you tell me what charecters are in the latest Avengers movie releasing on 18th December 2026?",
        ] {
            assert!(super::needs_web(q) || super::needs_source(q), "{q}");
        }
    }
}

/// Phase 8b: when Jarvis may propose a fact, and the owner's own route.
#[cfg(test)]
mod facts {
    #[test]
    fn lasting_statements() {
        for yes in [
            "my name is Ada",
            "actually, please call me Grace instead",
            "I drive a grey Corolla",
            "I live in Lisbon",
            "I'm moving to Porto next spring",
            "I moved to Lisbon last year",
            "I prefer tea over coffee",
            "I work as a pilot",
            "I work at the airport",
            "I'm allergic to peanuts",
            "my birthday is on the 3rd of May",
            "I have a cat called Miso",
            "I have two dogs",
        ] {
            assert!(super::lasting_statement(yes), "{yes}");
        }
        for no in [
            "I drive to work at 9",
            "I'm moving the meeting to Friday",
            "what is my name?",
            "do you know where I live",
            "call me back later",
            "can you call me Ada?",
            "tell me a joke",
            "I have a question about Rust",
            "I have a meeting at 3",
            "I drove to the shop",
            "remember that I drive a grey Corolla",
        ] {
            assert!(!super::lasting_statement(no), "{no}");
        }
    }

    #[test]
    fn remember_requests() {
        for (input, fact) in [
            (
                "remember that I drive a grey Corolla",
                "I drive a grey Corolla",
            ),
            (
                "Please remember that my cat is called Miso.",
                "my cat is called Miso",
            ),
            ("please remember I take my tea black", "I take my tea black"),
            ("/remember The owner flies planes", "The owner flies planes"),
            ("remember that Ada is my sister", "Ada is my sister"),
            // These state something, though they start like "that song".
            (
                "remember that one of my daughters is allergic to nuts",
                "one of my daughters is allergic to nuts",
            ),
            (
                "remember that movie night is on Fridays",
                "movie night is on Fridays",
            ),
            (
                "remember that book club meets on Tuesdays",
                "book club meets on Tuesdays",
            ),
            (
                "remember that my place in the queue is 3",
                "my place in the queue is 3",
            ),
            ("/remember that song is mine", "that song is mine"),
            (
                "Jarvis, remember that I am left-handed!",
                "I am left-handed",
            ),
        ] {
            assert_eq!(
                super::remember_request(input).as_deref(),
                Some(fact),
                "{input}"
            );
        }
        for input in [
            "remember to buy milk",
            "please remember to call mum",
            // "that" points at something: a question in all but the mark.
            "remember that song from the 90s with the whistling",
            "Remember that time we broke the build?!",
            "please remember that movie about the two magicians",
            "jarvis, remember that one restaurant by the river",
            "remember that old song from the 90s",
            "remember that time I broke the build",
            "remember that joke!",
            "do you remember my name?",
            "I remember that day",
            "remember that?",
            "/remember",
            "what did I ask you to remember?",
        ] {
            assert_eq!(super::remember_request(input), None, "{input}");
        }
    }

    #[test]
    fn remember_that_is_routed_to_the_tool_with_the_owners_words() {
        for input in [
            "remember that I drive a grey Corolla",
            "/remember I drive a grey Corolla",
        ] {
            assert_eq!(
                super::route(input),
                super::Route::Tool {
                    name: "memory.remember".into(),
                    args: serde_json::json!({ "fact": "I drive a grey Corolla" }),
                },
                "{input}"
            );
        }
        // A lasting statement leaves the call to the model.
        assert_eq!(super::route("my name is Ada"), super::Route::Model);
        assert_eq!(super::route("I drive to work at 9"), super::Route::Direct);
    }
}
