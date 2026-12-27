//! Turns a reply, as it streams in, into sentences worth saying aloud:
//! no Markdown, no code, and not the whole of a very long answer.

/// Characters spoken before the rest is left on screen.
const LIMIT: usize = 900;

#[derive(Default)]
pub struct Speakable {
    /// Bytes of the reply already dealt with.
    done: usize,
    in_code: bool,
    said_code: bool,
    said: usize,
    cut: bool,
}

impl Speakable {
    /// Nothing more of this reply is wanted.
    pub fn mute(&mut self) {
        self.cut = true;
    }

    /// `reply` is everything received so far. Returns the new sentences.
    pub fn feed(&mut self, reply: &str, finished: bool) -> Vec<String> {
        let mut out = Vec::new();
        while !self.cut {
            let Some(rest) = reply.get(self.done..).filter(|r| !r.is_empty()) else {
                break;
            };
            let line_end = rest.find('\n');
            let line = &rest[..line_end.unwrap_or(rest.len())];
            let start = line.trim_start();
            // A code fence or table row is only known once its line is whole.
            if start.starts_with("```") || start.starts_with('`') && start.len() < 3 {
                if line_end.is_none() && !finished {
                    break;
                }
                if start.starts_with("```") {
                    self.in_code = !self.in_code;
                    self.done += line_end.map_or(rest.len(), |i| i + 1);
                    if self.in_code && !self.said_code {
                        self.said_code = true;
                        self.push("The code is on screen.", &mut out);
                    }
                    continue;
                }
            }
            if self.in_code {
                if line_end.is_none() && !finished {
                    break;
                }
                self.done += line_end.map_or(rest.len(), |i| i + 1);
                continue;
            }
            let take = match sentence_end(line) {
                Some(end) => end,
                None if line_end.is_some() => line.len() + 1,
                None if finished => rest.len(),
                None => break,
            };
            let piece = rest[..take.min(rest.len())].to_string();
            self.done += take.min(rest.len());
            let text = plain(&piece);
            if !text.is_empty() {
                self.push(&text, &mut out);
            }
        }
        out
    }

    fn push(&mut self, text: &str, out: &mut Vec<String>) {
        if self.said + text.len() > LIMIT && self.said > 0 {
            self.cut = true;
            out.push("The rest is on screen.".into());
            return;
        }
        self.said += text.len();
        out.push(shorten(text));
    }
}

/// A single enormous sentence is cut at a word.
fn shorten(text: &str) -> String {
    if text.len() <= LIMIT {
        return text.into();
    }
    let mut end = LIMIT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let end = text[..end].rfind(' ').unwrap_or(end);
    format!("{}. The rest is on screen.", &text[..end])
}

/// Just past the first `.`, `!` or `?` that is followed by a space. "3.5" and
/// list numbers do not count.
fn sentence_end(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    (0..bytes.len().saturating_sub(1)).find_map(|i| {
        let stop = matches!(bytes[i], b'.' | b'!' | b'?') && bytes[i + 1] == b' ';
        let number = bytes[i] == b'.' && line[..i].trim().bytes().all(|b| b.is_ascii_digit());
        (stop && !number).then_some(i + 2)
    })
}

/// One sentence or line without its Markdown.
pub fn plain(text: &str) -> String {
    let mut line = text.trim();
    if line.starts_with('|') || line.chars().all(|c| "-=*_| :".contains(c)) {
        return String::new();
    }
    line = line.trim_start_matches(['#', '>']).trim_start();
    for bullet in ["- ", "* ", "+ ", "• "] {
        line = line.strip_prefix(bullet).unwrap_or(line);
    }
    let mut out = String::new();
    let mut rest = line;
    // [words](address) keeps the words.
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let link = after
            .find("](")
            .and_then(|mid| after[mid + 2..].find(')').map(|end| (mid, mid + 2 + end)));
        match link {
            Some((mid, end)) => {
                out.push_str(&rest[..open]);
                out.push_str(&after[..mid]);
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[..=open]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out.split_whitespace()
        .map(|word| {
            if word.starts_with("http://") || word.starts_with("https://") {
                "a link".into()
            } else {
                word.replace(['*', '`', '~'], "").replace("__", "")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentences_come_out_as_they_complete() {
        let mut s = Speakable::default();
        assert!(s.feed("Hello the", false).is_empty());
        assert_eq!(s.feed("Hello there. How are", false), ["Hello there."]);
        assert_eq!(s.feed("Hello there. How are you? Good", false), ["How are you?"]);
        assert_eq!(s.feed("Hello there. How are you? Good", true), ["Good"]);
        assert!(s.feed("Hello there. How are you? Good", true).is_empty());
    }

    #[test]
    fn markdown_and_code_are_not_read() {
        let reply = "## Fix\n- Use **this** `call`:\n```rust\nlet x = 1. 2;\n```\nSee [the docs](https://a.b/c) at https://d.e now.\n| a | b |\n|---|---|\n1. First step. Done";
        let said = Speakable::default().feed(reply, true);
        assert_eq!(
            said,
            [
                "Fix",
                "Use this call:",
                "The code is on screen.",
                "See the docs at a link now.",
                "1. First step.",
                "Done"
            ]
        );
    }

    #[test]
    fn a_long_answer_stops_partway() {
        let reply = "This is a sentence that goes on for a while. ".repeat(60);
        let said = Speakable::default().feed(&reply, true);
        assert_eq!(said.last().unwrap(), "The rest is on screen.");
        assert!(said.iter().map(String::len).sum::<usize>() < 1000);
        assert!(Speakable::default().feed(&"word ".repeat(600), true)[0].len() < 950);
    }
}
