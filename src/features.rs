//! Features of a prompt and of an agent response that the client computes
//! on the machine. Each feature is a fixed value or a bucket, so the text
//! never leaves the machine. The server classifies the turn from them.

use serde_json::{json, Value};

/// A prompt with no paste markers and this many lines or more counts as a
/// paste, as an estimate.
const PASTE_LINES: usize = 10;

/// Words that change nothing in an acknowledgement, as in "yes please".
const FILLER: [&str; 11] = [
    "please", "pls", "plz", "thanks", "thx", "bitte", "danke", "merci", "svp", "gracias", "porfa",
];

/// Acknowledgements, after `normalize`, in a few languages.
const ACKS: [(&str, &[&str]); 3] = [
    (
        "continue",
        &[
            "continue",
            "go on",
            "keep going",
            "carry on",
            "proceed",
            "next",
            "resume",
            "go",
            "ok continue",
            "yes continue",
            "weiter",
            "mach weiter",
            "continuer",
            "continuez",
            "vas y",
            "sigue",
            "continua",
            "continúa",
            "adelante",
        ],
    ),
    (
        "approve",
        &[
            "yes",
            "y",
            "yep",
            "yeah",
            "yup",
            "ok",
            "okay",
            "k",
            "sure",
            "lgtm",
            "looks good",
            "sounds good",
            "do it",
            "go ahead",
            "yes go ahead",
            "ok go ahead",
            "yes do it",
            "approved",
            "agreed",
            "correct",
            "fine",
            "perfect",
            "great",
            "ja",
            "oui",
            "sí",
            "si",
            "sim",
            "claro",
            "daccord",
            "vale",
            "dale",
        ],
    ),
    (
        "retry",
        &[
            "try again",
            "retry",
            "again",
            "fix it",
            "still broken",
            "still failing",
            "still not working",
            "doesnt work",
            "not working",
            "same error",
            "nochmal",
            "noch mal",
            "erneut",
            "réessaie",
            "encore",
            "otra vez",
            "de nuevo",
            "intenta de nuevo",
            "inténtalo de nuevo",
        ],
    ),
];

/// The features of one prompt:
///
/// - `own_length`: the characters outside paste blocks, as a bucket.
/// - `paste_ratio`: `none`, `low` (under 50%) or `high` (50% or more) of
///   the characters inside `<pasted_content>` blocks.
/// - `paste_estimated`: true when the prompt has no paste markers. The
///   ratio is then `high` for 10 lines or more, else `none`.
/// - `structure`: the flags `code_block`, `stack_trace`, `diff`, `url` and
///   `file_path` that the whole prompt has.
/// - `ack`: `continue`, `approve`, `retry` or `none` for the own text.
pub fn prompt_features(text: &str) -> Value {
    let (own, pasted, marked) = split_pastes(text);
    let own = own.trim();
    let own_chars = own.chars().count();
    let ratio = if marked {
        match pasted {
            0 => "none",
            p if p * 2 < p + own_chars => "low",
            _ => "high",
        }
    } else if text.lines().count() >= PASTE_LINES {
        "high"
    } else {
        "none"
    };
    let structure: Vec<&str> = [
        ("code_block", code_block(text)),
        ("stack_trace", stack_trace(text)),
        ("diff", diff(text)),
        ("url", text.contains("http://") || text.contains("https://")),
        ("file_path", text.split_whitespace().any(file_path)),
    ]
    .into_iter()
    .filter_map(|(flag, has)| has.then_some(flag))
    .collect();
    json!({
        "own_length": bucket(own_chars),
        "paste_ratio": ratio,
        "paste_estimated": !marked,
        "structure": structure,
        "ack": ack(own),
    })
}

/// Whether the last response of the agent ends with a question to the human.
pub fn ends_with_question(text: &str) -> bool {
    let end = text.trim_end_matches(|c: char| c.is_whitespace() || "*_`)\"'”’»".contains(c));
    end.ends_with('?') || end.ends_with('？')
}

fn bucket(chars: usize) -> &'static str {
    match chars {
        0 => "0",
        1..=19 => "1-19",
        20..=99 => "20-99",
        100..=499 => "100-499",
        500..=1999 => "500-1999",
        _ => "2000+",
    }
}

/// The own text, the number of pasted characters and whether the text has
/// paste markers. Claude Code puts a paste between
/// `<pasted_content id="…">` and `</pasted_content id="…">`.
fn split_pastes(text: &str) -> (String, usize, bool) {
    let mut own = String::new();
    let mut pasted = 0;
    let mut marked = false;
    let mut rest = text;
    while let Some(open) = rest.find("<pasted_content") {
        marked = true;
        own.push_str(&rest[..open]);
        let after = &rest[open..];
        let body = after.find('>').map_or(after.len(), |i| i + 1);
        let after = &after[body..];
        let (inside, next) = match after.find("</pasted_content") {
            Some(close) => {
                let tail = &after[close..];
                let end = tail.find('>').map_or(tail.len(), |i| i + 1);
                (&after[..close], &tail[end..])
            }
            None => (after, ""),
        };
        pasted += inside.trim().chars().count();
        rest = next;
    }
    own.push_str(rest);
    (own, pasted, marked)
}

/// Lowercase words without punctuation, without filler words. An
/// apostrophe joins its word, as in "doesnt".
fn normalize(text: &str) -> String {
    let cleaned: String = text
        .to_lowercase()
        .chars()
        .filter(|c| !matches!(c, '\'' | '’'))
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    cleaned
        .split_whitespace()
        .filter(|w| !FILLER.contains(w))
        .collect::<Vec<_>>()
        .join(" ")
}

fn ack(own: &str) -> &'static str {
    let phrase = normalize(own);
    ACKS.iter()
        .find(|(_, phrases)| phrases.contains(&phrase.as_str()))
        .map_or("none", |(category, _)| category)
}

fn code_block(text: &str) -> bool {
    text.lines().any(|l| {
        let l = l.trim_start();
        l.starts_with("```") || l.starts_with("~~~")
    })
}

/// A colon right before a digit, as in `app.js:10`.
fn line_number(line: &str) -> bool {
    line.as_bytes()
        .windows(2)
        .any(|w| w[0] == b':' && w[1].is_ascii_digit())
}

/// Frames of Python, JavaScript, Java, Rust, Elixir, Go and Ruby traces. A
/// JavaScript or Java frame (`at f (app.js:10:5)`) needs a second one,
/// because one such line can be prose.
fn stack_trace(text: &str) -> bool {
    let mut frames = 0;
    for line in text.lines() {
        let l = line.trim_start();
        let strong = l.starts_with("Traceback (most recent call last)")
            || (l.starts_with("File \"") && l.contains(", line "))
            || l.contains("panicked at")
            || l.starts_with("** (")
            || l.starts_with("Exception in thread")
            || l.starts_with("Caused by:")
            || (l.starts_with("goroutine ") && l.contains('['))
            || (l.starts_with("from ") && l.contains(":in ") && line_number(l));
        if strong {
            return true;
        }
        if l.starts_with("at ") && line_number(l) {
            frames += 1;
        }
    }
    frames >= 2
}

fn diff(text: &str) -> bool {
    let lines: Vec<&str> = text.lines().collect();
    lines
        .iter()
        .any(|l| l.starts_with("diff --git") || l.starts_with("@@ -"))
        || lines
            .windows(2)
            .any(|w| w[0].starts_with("--- ") && w[1].starts_with("+++ "))
}

/// A word that names a file: it starts with `./`, `../` or `~/`, it starts
/// with `/` and has a second `/`, or it has a `/` and its last part has an
/// extension. A URL is not a path, and a slash command such as `/deploy` is
/// not a path.
fn file_path(word: &str) -> bool {
    let word = word.trim_matches(|c: char| "()[]<>{}\"'`,;:".contains(c));
    if word.contains("://") || !word.contains('/') {
        return false;
    }
    let rooted = ["./", "../", "~/"]
        .iter()
        .any(|p| word.starts_with(p) && word.len() > p.len())
        || (word.starts_with('/') && word[1..].contains('/'));
    let extension = word
        .rsplit('/')
        .next()
        .and_then(|last| last.rsplit_once('.'))
        .is_some_and(|(name, ext)| {
            !name.is_empty()
                && (1..=5).contains(&ext.len())
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
        });
    rooted || extension
}
