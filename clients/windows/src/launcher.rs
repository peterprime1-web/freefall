//! "Open X" and "close X", handled on this computer without a model. Anything
//! that does not name a known app is left for the usual handling.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Open(String),
    Close(String),
    /// Bring an open window to the front.
    Switch(String),
}

fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '+' && c != '#')
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}

/// The whole message dismisses Primus: "that will be all, thank you",
/// "okay, close Primus". A bare "thank you" or "okay" does not.
pub fn dismisses(text: &str) -> bool {
    const FILLER: &[&str] = &[
        "okay", "ok", "alright", "right", "so", "well", "thanks", "thank", "you", "very", "much", "please", "now",
        "then", "primus", "for", "today", "can", "could", "yes", "no",
    ];
    let plain = text.to_lowercase().replace(['\'', '\u{2019}'], "");
    let all = words(&plain);
    let core: Vec<&str> = all.iter().map(String::as_str).filter(|w| !FILLER.contains(w)).collect();
    let core = core.join(" ");
    let named = all.iter().any(|w| w == "primus");
    matches!(
        core.as_str(),
        "that will be all"
            | "that would be all"
            | "thatll be all"
            | "that is all"
            | "thats all"
            | "goodbye"
            | "good bye"
            | "bye"
            | "close yourself"
            | "shut yourself down"
    ) || (named && matches!(core.as_str(), "close" | "exit" | "quit" | "shut down"))
        || matches!(all.join(" ").as_str(), "you can close now" | "okay you can close")
}

/// A plain request to open or close one thing, or None.
pub fn parse(text: &str) -> Option<Request> {
    let mut said = words(text);
    while said
        .first()
        .is_some_and(|w| ["please", "can", "could", "you", "hey", "primus"].contains(&w.as_str()))
    {
        said.remove(0);
    }
    if said.is_empty() {
        return None;
    }
    let mut verb = said.remove(0);
    if ["switch", "go"].contains(&verb.as_str()) && said.first().is_some_and(|w| w == "to") {
        said.remove(0);
        verb = "switch".into();
    }
    said.retain(|w| !["the", "app", "application", "program", "please", "for", "me", "my"].contains(&w.as_str()));
    // Longer or compound sentences are tasks, not a launch.
    if said.is_empty() || said.len() > 4 || said.iter().any(|w| ["and", "then", "in", "on"].contains(&w.as_str())) {
        return None;
    }
    let name = said.join(" ");
    match verb.as_str() {
        "open" | "launch" | "start" => Some(Request::Open(name)),
        "close" | "quit" | "exit" => Some(Request::Close(name)),
        "switch" => Some(Request::Switch(name)),
        _ => None,
    }
}

fn covers(query: &[String], name: &[String]) -> bool {
    !query.is_empty() && query.iter().all(|q| name.iter().any(|n| n == q))
}

/// The entries of `names` that `query` means: exact names win, otherwise
/// every name containing all of its words.
pub fn matches(query: &str, names: &[String]) -> Vec<usize> {
    let query = words(query);
    let exact: Vec<usize> = (0..names.len()).filter(|i| words(&names[*i]) == query).collect();
    if !exact.is_empty() {
        return exact;
    }
    (0..names.len())
        .filter(|i| !names[*i].to_lowercase().contains("uninstall") && covers(&query, &words(&names[*i])))
        .collect()
}

/// The open windows `query` means, as indexes into `(program, title)`.
/// A program name takes all of its windows; a title must point at one program.
pub fn matching_windows(query: &str, open: &[(String, String)]) -> Result<Vec<usize>, Vec<String>> {
    let query = words(query);
    let program: Vec<usize> = (0..open.len())
        .filter(|i| {
            let stem = open[*i].0.to_lowercase();
            let stem = stem.trim_end_matches(".exe");
            let spoken = match stem {
                "msedge" => "edge",
                "winword" => "word",
                "powerpnt" => "powerpoint",
                "calculatorapp" => "calculator",
                other => other,
            };
            query.len() == 1 && (query[0] == stem || query[0] == spoken)
        })
        .collect();
    if !program.is_empty() {
        return Ok(program);
    }
    let titled: Vec<usize> = (0..open.len())
        .filter(|i| covers(&query, &words(&open[*i].1)))
        .collect();
    if titled.len() > 1 {
        return Err(titled.into_iter().map(|i| open[i].1.clone()).collect());
    }
    Ok(titled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn only_plain_open_and_close_requests_are_taken() {
        assert_eq!(parse("Open Notepad"), Some(Request::Open("notepad".into())));
        assert_eq!(parse("switch to Chrome"), Some(Request::Switch("chrome".into())));
        assert_eq!(parse("go to sleep and dream"), None);
        assert_eq!(
            parse("can you close the calculator app, please"),
            Some(Request::Close("calculator".into()))
        );
        for task in [
            "open Notepad and type hi",
            "open a new tab in Chrome",
            "what is open",
            "open",
            "type open",
        ] {
            assert_eq!(parse(task), None, "{task}");
        }
    }

    #[test]
    fn only_a_whole_farewell_dismisses_primus() {
        for bye in [
            "That will be all, thank you.",
            "that\u{2019}s all",
            "Okay, close Primus",
            "thank you Primus, goodbye",
            "please exit primus now",
            "you can close now",
        ] {
            assert!(dismisses(bye), "{bye}");
        }
        for other in [
            "thank you",
            "okay",
            "close",
            "close Notepad",
            "is that all?  I expected more",
            "how do I say goodbye in French",
            "that will be all for the introduction, now write the body",
            "how do I close Primus",
        ] {
            assert!(!dismisses(other), "{other}");
        }
    }

    #[test]
    fn installed_names_match_exactly_first() {
        let apps = names(&[
            "Word",
            "WordPad",
            "Google Chrome",
            "Uninstall Google Chrome",
            "Visual Studio Code",
        ]);
        assert_eq!(matches("word", &apps), [0]);
        assert_eq!(matches("chrome", &apps), [2]);
        assert_eq!(matches("studio code", &apps), [4]);
        assert!(matches("tab", &apps).is_empty());
    }

    #[test]
    fn closing_takes_a_program_or_one_titled_window() {
        let open = [
            ("chrome.exe".to_string(), "Inbox - Chrome".to_string()),
            ("chrome.exe".to_string(), "News - Chrome".to_string()),
            ("notepad.exe".to_string(), "notes - Notepad".to_string()),
            ("winword.exe".to_string(), "notes - Word".to_string()),
        ];
        assert_eq!(matching_windows("chrome", &open), Ok(vec![0, 1]));
        assert_eq!(matching_windows("word", &open), Ok(vec![3]));
        assert_eq!(matching_windows("inbox", &open), Ok(vec![0]));
        assert!(matching_windows("notes", &open).is_err());
        assert_eq!(matching_windows("this tab", &open), Ok(vec![]));
    }
}
