//! "Open X" and "close X", handled on this computer without a model. Anything
//! that does not name a known app is left for the usual handling.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Open(String),
    Close(String),
    /// Put away a pop-up in an open app.
    ClosePopup,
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
    if said.is_empty() || said.len() > 6 || said.iter().any(|w| ["and", "then", "in", "on"].contains(&w.as_str())) {
        return None;
    }
    let name = said.join(" ");
    if ["close", "dismiss", "quit", "exit"].contains(&verb.as_str()) || verb == "clear" {
        let what: Vec<&str> = said
            .iter()
            .map(String::as_str)
            .filter(|w| !["that", "this", "a", "annoying"].contains(w))
            .collect();
        if matches!(
            what.join(" ").as_str(),
            "popup"
                | "popups"
                | "pop up"
                | "pop ups"
                | "dialog"
                | "dialogue"
                | "dialog box"
                | "popup window"
                | "pop up window"
        ) {
            return Some(Request::ClosePopup);
        }
    }
    match verb.as_str() {
        "open" | "launch" | "start" => Some(Request::Open(name)),
        "close" | "quit" | "exit" => Some(Request::Close(name)),
        "switch" => Some(Request::Switch(name)),
        _ => None,
    }
}

/// "open Notepad and write a story": the app to open, then what to do in it.
pub fn parse_chain(text: &str) -> Option<(String, String)> {
    let said: Vec<&str> = text.split_whitespace().collect();
    let plain: Vec<String> = said.iter().map(|w| words(w).join(" ")).collect();
    let mut at = plain
        .iter()
        .position(|w| !["please", "can", "could", "you", "hey", "primus"].contains(&w.as_str()))?;
    if !["open", "launch", "start"].contains(&plain[at].as_str()) {
        return None;
    }
    at += 1;
    let join = (at..plain.len()).find(|i| plain[*i] == "and" || plain[*i] == "then")?;
    let mut rest = join + 1;
    if plain.get(rest).is_some_and(|w| w == "then") {
        rest += 1;
    }
    let app: Vec<&str> = plain[at..join]
        .iter()
        .map(String::as_str)
        .filter(|w| !["the", "app", "application", "program", "up", "my"].contains(w))
        .collect();
    let task = said.get(rest..)?.join(" ");
    if app.is_empty() || app.len() > 6 || task.is_empty() {
        return None;
    }
    Some((app.join(" "), task))
}

/// "a new Microsoft Word document" means Word, with a blank page.
pub fn blank_word(name: &str) -> bool {
    let said = words(name);
    said.iter().any(|w| w == "word")
        && said.iter().all(|w| {
            [
                "a",
                "an",
                "new",
                "blank",
                "empty",
                "microsoft",
                "ms",
                "word",
                "document",
                "doc",
                "file",
            ]
            .contains(&w.as_str())
        })
        && said
            .iter()
            .any(|w| ["new", "blank", "empty", "document", "doc", "file"].contains(&w.as_str()))
}

/// The name Windows is likely to list the app under.
pub fn app_name(name: &str) -> String {
    if blank_word(name) || ["microsoft word", "ms word"].contains(&name) {
        "word".into()
    } else {
        name.into()
    }
}

/// An ordinary https address, safe to hand to the browser.
pub fn web_link(url: &str) -> bool {
    url.len() <= 2000
        && url
            .strip_prefix("https://")
            .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'))
        && url.chars().all(|c| c.is_ascii_graphic() && !"\"<>\\^`{|}".contains(c))
}

/// What a typed or spoken message asks Primus to do on screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// In a named app, by the name people use for it.
    In(String),
    /// In whatever the user is looking at.
    Here,
}

const APPS: &[&str] = &[
    "word",
    "excel",
    "powerpoint",
    "notepad",
    "chrome",
    "edge",
    "firefox",
    "brave",
    "browser",
    "outlook",
    "spotify",
    "calculator",
    "paint",
    "whatsapp",
    "telegram",
    "discord",
    "settings",
    "onenote",
    "teams",
    "zoom",
    "vscode",
];

/// Recognises a request to act in an app without the "Use computer" button.
/// Questions and ordinary writing stay in the chat. A wrong yes costs one
/// "Cancel": nothing is read or done before the approval.
pub fn acts_in(text: &str) -> Option<Act> {
    let all = words(text);
    let mut said: &[String] = &all;
    while said.first().is_some_and(|w| {
        [
            "please", "can", "could", "you", "hey", "primus", "okay", "ok", "now", "then", "also", "and", "help", "me",
        ]
        .contains(&w.as_str())
    }) {
        said = &said[1..];
    }
    let said: Vec<&str> = said.iter().map(String::as_str).collect();
    let first = *said.first()?;
    let second = said.get(1).copied().unwrap_or_default();
    let direct = match first {
        "click" | "tap" | "scroll" => true,
        "press" => second != "release",
        "type" => second != "of",
        _ => false,
    };
    const VERBS: &[&str] = &[
        "write",
        "add",
        "insert",
        "paste",
        "search",
        "create",
        "make",
        "draft",
        "put",
        "enter",
        "format",
        "bold",
        "save",
        "send",
        "reply",
        "play",
        "pause",
        "go",
        "set",
        "change",
        "rename",
        "highlight",
        "copy",
        "close",
        "compose",
        "select",
        "fill",
        "draw",
        "calculate",
        "message",
        "post",
        "browse",
        "look",
        "visit",
        "use",
    ];
    if !direct && !VERBS.contains(&first) {
        return None;
    }
    // "… in Word", "… into my new Excel sheet", "search cats on Chrome".
    const SKIP: &[&str] = &["the", "my", "a", "an", "new", "blank", "microsoft", "google", "ms"];
    let named = (0..said.len()).rev().find_map(|at| {
        let word = said[at];
        if !["in", "into", "inside", "on", "to", "use"].contains(&word) {
            return None;
        }
        let mut next = at + 1;
        while said.get(next).is_some_and(|w| SKIP.contains(w)) {
            next += 1;
        }
        let app = *said.get(next).filter(|w| APPS.contains(w))?;
        // "on" and "to" only at the end: "an essay on chrome extensions".
        let tail = said[next + 1..]
            .iter()
            .all(|w| ["app", "window", "document", "doc", "for", "me", "please"].contains(w));
        (word != "on" && word != "to" || tail).then(|| app.to_string())
    });
    if let Some(app) = named {
        return Some(Act::In(app));
    }
    let here = said.windows(2).any(|w| {
        ["in", "into", "on"].contains(&w[0]) && w[1] == "it"
            || w[0] == "this" && ["window", "app", "document", "tab", "box", "field"].contains(&w[1])
    });
    (direct || here).then_some(Act::Here)
}

/// Whether a message the phrases above missed is worth asking the model about.
pub fn may_be_action(text: &str) -> bool {
    const VERBS: &[&str] = &[
        "open", "launch", "start", "run", "fire", "pull", "bring", "load", "create", "make", "new", "write", "type",
    ];
    // Verbs common in chat count only when they point at something on screen.
    const ON_SCREEN: &[&str] = &[
        "add",
        "insert",
        "paste",
        "bold",
        "underline",
        "save",
        "send",
        "print",
        "delete",
        "highlight",
        "search",
        "change",
        "select",
        "fill",
    ];
    const POINTS: &[&str] = &["this", "that", "it", "button", "tab", "window", "document"];
    let said = words(text);
    let any = |list: &[&str]| said.iter().any(|w| list.contains(&w.as_str()));
    any(VERBS) || (any(ON_SCREEN) && any(POINTS))
}

/// Whether the model says the message is for the app already on screen.
pub fn route_here(raw: &str) -> bool {
    raw.find('{')
        .zip(raw.rfind('}'))
        .and_then(|(a, b)| raw.get(a..=b))
        .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
        .is_some_and(|v| v["app"].is_null() && v["use_computer"].as_bool() == Some(true))
}

pub fn route_prompt(text: &str, names: &[String]) -> String {
    format!(
        "Decide whether this message to a Windows assistant asks it to open an installed app, possibly to do something in it.\nMessage: {text}\nInstalled apps: {}\nReturn ONLY JSON {{\"app\":string|null,\"task\":string,\"blank_document\":boolean,\"use_computer\":boolean}}. \"use_computer\" is true when the user wants something clicked, typed or changed in an app already on screen and names no app; then \"app\" is null. \"app\" is copied exactly from the list. \"task\" is what to do once it is open, or empty if only opening was asked. \"blank_document\" is true only for Word when a new or empty document is wanted. Use a null app for questions, chat, writing that should be answered in this window, or when unsure.",
        serde_json::json!(names)
    )
}

/// The app (as an index into `names`), the task and whether to start blank.
pub fn parse_route(raw: &str, names: &[String]) -> Option<(usize, String, bool)> {
    let json = raw.get(raw.find('{')?..=raw.rfind('}')?)?;
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let app = value["app"].as_str()?;
    let index = names.iter().position(|n| n == app)?;
    let task = value["task"].as_str().unwrap_or_default().trim().to_string();
    let blank = value["blank_document"].as_bool() == Some(true) && app.eq_ignore_ascii_case("word");
    Some((index, task, blank))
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
    fn only_plain_https_links_are_opened() {
        assert!(web_link("https://www.google.com/search?q=rain"));
        for bad in [
            "http://a.com",
            "file:///c:/x.exe",
            "https://",
            "https:///x",
            "https://a.com/\" /c calc",
            "calc",
        ] {
            assert!(!web_link(bad), "{bad}");
        }
    }

    #[test]
    fn requests_to_act_are_recognised_without_the_button() {
        let word = || Some(Act::In("word".into()));
        assert_eq!(acts_in("Write a 200 word essay about rain in Word"), word());
        assert_eq!(
            acts_in("can you type my address into the new Microsoft Word document"),
            word()
        );
        assert_eq!(
            acts_in("search for cheap laptops on Chrome"),
            Some(Act::In("chrome".into()))
        );
        assert_eq!(acts_in("click the blue button"), Some(Act::Here));
        assert_eq!(acts_in("add a title to this document"), Some(Act::Here));
    }

    #[test]
    fn questions_and_ordinary_writing_stay_in_the_chat() {
        for said in [
            "how do I add a table in Word",
            "what is a macro in Excel",
            "write me a 200 word essay about rain",
            "write an essay on chrome extensions",
            "explain this in one word",
            "type of triangles",
            "make me a study plan",
        ] {
            assert_eq!(acts_in(said), None, "{said}");
        }
    }

    #[test]
    fn closing_a_pop_up_is_not_closing_an_app() {
        for said in ["close the popup", "dismiss that pop-up", "please close this dialog box"] {
            assert_eq!(parse(said), Some(Request::ClosePopup), "{said}");
        }
        assert_eq!(parse("close Word"), Some(Request::Close("word".into())));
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
    fn open_and_do_is_split_into_app_and_task() {
        assert_eq!(
            parse_chain("Open Notepad and write a short story"),
            Some(("notepad".into(), "write a short story".into()))
        );
        assert_eq!(
            parse_chain("can you open the calculator, then add 2 and 3"),
            Some(("calculator".into(), "add 2 and 3".into()))
        );
        assert_eq!(parse_chain("open Notepad"), None);
        assert_eq!(parse_chain("write a story and save it"), None);
    }

    #[test]
    fn a_word_document_means_word_with_a_blank_page() {
        let (name, task) = parse_chain("open a new Microsoft Word document and write a poem").unwrap();
        assert!(blank_word(&name));
        assert_eq!((app_name(&name).as_str(), task.as_str()), ("word", "write a poem"));
        assert!(!blank_word("word"));
        assert!(!blank_word("wordpad"));
    }

    #[test]
    fn the_model_can_only_pick_an_installed_app() {
        let names = vec!["Word".to_string(), "Notepad".to_string()];
        let raw = "```json\n{\"app\":\"Word\",\"task\":\"write a letter\",\"blank_document\":true}\n```";
        assert_eq!(parse_route(raw, &names), Some((0, "write a letter".into(), true)));
        assert_eq!(parse_route(r#"{"app":"Evil","task":""}"#, &names), None);
        assert_eq!(parse_route(r#"{"app":null,"task":""}"#, &names), None);
        assert!(may_be_action("I need you to fire up Word"));
        assert!(!may_be_action("what is the capital of France"));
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
