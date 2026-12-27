//! What a transcript asks of the voice mode itself, and which way the rest
//! goes. Everything else is handled exactly as if it had been typed.
use crate::launcher;

#[derive(Debug, PartialEq)]
pub enum Heard {
    /// End the voice conversation: "stop", "that's all, thank you".
    End,
    /// Quit the app, only when Primus is named: "close Primus".
    CloseApp,
    Request(String),
}

fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace(['\'', '\u{2019}'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, &y) in b.iter().enumerate() {
            let next = (diagonal + usize::from(x != y)).min(row[j] + 1).min(row[j + 1] + 1);
            diagonal = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

/// Removes a leading wake phrase, allowing for how recognizers spell a name
/// ("Hey Primos", "hey prime us").
pub fn after_wake(transcript: &str, phrase: &str) -> String {
    let wanted = words(phrase);
    let target = wanted.join("");
    let said: Vec<(usize, &str)> = transcript
        .split_whitespace()
        .map(|w| (w.as_ptr() as usize - transcript.as_ptr() as usize + w.len(), w))
        .collect();
    let mut best: Option<(usize, usize)> = None;
    for take in wanted.len().saturating_sub(1).max(1)..=wanted.len() + 1 {
        if take > said.len() {
            break;
        }
        let joined: String = said[..take].iter().flat_map(|(_, w)| words(w)).collect();
        let off = distance(&joined, &target);
        if off <= target.len() / 4 && best.is_none_or(|(d, _)| off < d) {
            best = Some((off, said[take - 1].0));
        }
    }
    match best {
        Some((_, end)) => transcript[end..]
            .trim_start_matches(|c: char| !c.is_alphanumeric())
            .trim()
            .into(),
        None => transcript.trim().into(),
    }
}

pub fn classify(text: &str) -> Heard {
    let said = words(text);
    let all = said.join(" ");
    let named = said.iter().any(|w| w == "primus");
    let core: Vec<&str> = said
        .iter()
        .map(String::as_str)
        .filter(|w| !["okay", "ok", "please", "primus", "now", "then", "no", "alright"].contains(w))
        .collect();
    let core = core.join(" ");
    if (named && ["close", "exit", "quit", "shut down"].contains(&core.as_str())) || all == "close yourself" {
        return Heard::CloseApp;
    }
    let ends = [
        "stop",
        "stop talking",
        "stop listening",
        "be quiet",
        "cancel",
        "never mind",
        "nevermind",
        "thank you",
        "thanks",
        "thats all",
        "that is all",
        "thats all thank you",
        "thats all thanks",
        "thank you thats all",
        "thanks thats all",
        "end conversation",
    ];
    if ends.contains(&core.as_str()) || (core.is_empty() && said.iter().any(|w| w == "no")) || launcher::dismisses(text)
    {
        return Heard::End;
    }
    Heard::Request(text.trim().into())
}

/// Which way a spoken request goes, matching what typing would do.
#[derive(Debug, PartialEq, Eq)]
pub enum Kind {
    Send,
    /// Needs to see the screen. Approval rules are the same as for typing.
    Screen,
    /// Needs to act in an app. Approval rules are the same as for the button.
    Computer,
}

pub fn kind(text: &str) -> Kind {
    let mut said = words(text);
    while said
        .first()
        .is_some_and(|w| ["please", "can", "could", "you", "help", "me"].contains(&w.as_str()))
    {
        said.remove(0);
    }
    let all = format!(" {} ", said.join(" "));
    let screen = [
        " screen ",
        " display ",
        " webpage ",
        " web page ",
        " website ",
        " this page ",
        " this error ",
        " this code ",
        " this form ",
        " what app am i using ",
        " what application am i using ",
    ];
    if screen.iter().any(|s| all.contains(s)) {
        return Kind::Screen;
    }
    match said.first().map(String::as_str) {
        Some("click" | "press" | "type" | "scroll" | "select" | "fill") => Kind::Computer,
        _ => Kind::Send,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wake_phrase_is_removed_from_the_transcript() {
        for said in [
            "Hey Primus, open my browser.",
            "hey primos open my browser.",
            "Hey prime us, open my browser.",
            "Hey, Primus! open my browser.",
        ] {
            assert_eq!(after_wake(said, "Hey Primus"), "open my browser.", "{said}");
        }
        assert_eq!(after_wake("Hey Primus.", "Hey Primus"), "");
        assert_eq!(
            after_wake("What is a prime number?", "Hey Primus"),
            "What is a prime number?"
        );
    }

    #[test]
    fn ending_closing_and_requests_are_told_apart() {
        for said in [
            "Stop.",
            "Thank you.",
            "That will be all, thank you.",
            "okay, never mind",
            "No.",
            "Goodbye",
        ] {
            assert_eq!(classify(said), Heard::End, "{said}");
        }
        for said in ["Close Primus.", "okay, quit Primus"] {
            assert_eq!(classify(said), Heard::CloseApp, "{said}");
        }
        for said in [
            "Close the browser",
            "stop the music in Spotify",
            "Thank you, now summarise my notes",
        ] {
            assert!(matches!(classify(said), Heard::Request(_)), "{said}");
        }
    }

    #[test]
    fn spoken_requests_take_the_same_routes_as_typed_ones() {
        assert_eq!(kind("What is this error on my screen?"), Kind::Screen);
        assert_eq!(kind("Summarise this webpage."), Kind::Screen);
        assert_eq!(kind("Explain this code"), Kind::Screen);
        assert_eq!(kind("Help me fill out this form"), Kind::Screen);
        assert_eq!(kind("Can you click the save button"), Kind::Computer);
        for said in [
            "Open my browser.",
            "Move this file into my coursework folder",
            "What did we discuss earlier?",
        ] {
            assert_eq!(kind(said), Kind::Send, "{said}");
        }
    }
}
