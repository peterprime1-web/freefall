//! Recognising a pop-up that is in the way, and the one button that puts it
//! away without agreeing to anything. Pure: it only reads the control list.

use freefall_client_core::protocol::AxElement;

/// Labels that only put a pop-up away, most preferred first. Nothing here
/// accepts, buys, signs in, installs, saves or deletes.
const DISMISS: &[&str] = &[
    "not now",
    "no thanks",
    "maybe later",
    "remind me later",
    "ask me later",
    "skip for now",
    "skip",
    "later",
    "dismiss",
    "close",
    "got it",
    "cancel",
];

/// A pop-up that mentions any of these is left for the user: putting it away
/// could lose their work or skip something only they should decide.
const LEAVE: &[&str] = &[
    "save",
    "unsaved",
    "delete",
    "overwrite",
    "replace",
    "recover",
    "password",
    "discard",
];

/// "Cancel" would stop these, so it is not pressed on them.
const BUSY: &[&str] = &[
    "download",
    "upload",
    "copying",
    "moving",
    "installing",
    "printing",
    "exporting",
    "syncing",
    "remaining",
    "progress",
];

fn label(e: &AxElement) -> String {
    let text = e.title.as_deref().or(e.label.as_deref()).unwrap_or_default();
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn rank(e: &AxElement) -> Option<usize> {
    let dialog = e.dialog.as_deref()?.to_lowercase();
    if e.enabled == Some(false)
        || !matches!(e.role.as_str(), "button" | "link")
        || LEAVE.iter().any(|word| dialog.contains(word))
    {
        return None;
    }
    let label = label(e);
    if label == "cancel" && BUSY.iter().any(|word| dialog.contains(word)) {
        return None;
    }
    DISMISS.iter().position(|d| *d == label)
}

/// Whether pressing this control only closes the pop-up it sits in.
pub fn dismiss_button(e: &AxElement) -> bool {
    rank(e).is_some()
}

/// The button to press to clear the pop-up in this control list, if there is
/// one that is safe to press.
pub fn find(elements: &[AxElement]) -> Option<&AxElement> {
    elements
        .iter()
        .filter_map(|e| Some((rank(e)?, e)))
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, e)| e)
}

/// The start of the pop-up's text, to tell the user what was closed.
pub fn describe(e: &AxElement) -> String {
    let dialog = e.dialog.as_deref().unwrap_or_default();
    let line = dialog.split_whitespace().collect::<Vec<_>>().join(" ");
    let short: String = line.chars().take(90).collect();
    let pressed = e.title.as_deref().or(e.label.as_deref()).unwrap_or("Close");
    format!("\"{short}\" (pressed {pressed})")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn button(title: &str, dialog: Option<&str>) -> AxElement {
        serde_json::from_value(serde_json::json!({
            "n": 1, "role": "button", "title": title, "dialog": dialog, "x": 0, "y": 0, "w": 10, "h": 10
        }))
        .unwrap()
    }

    #[test]
    fn a_sign_in_pop_up_is_put_off_not_accepted() {
        let d = Some("Sign in to get the most out of Office");
        let all = [button("Sign in", d), button("Close", d), button("Not now", d)];
        assert_eq!(find(&all).unwrap().title.as_deref(), Some("Not now"));
        assert!(!dismiss_button(&all[0]));
    }

    #[test]
    fn nothing_that_agrees_or_could_lose_work_is_pressed() {
        let licence = Some("License agreement");
        assert!(find(&[button("Accept", licence), button("OK", licence)]).is_none());
        let save = Some("Do you want to save your changes?");
        assert!(find(&[button("Don't Save", save), button("Cancel", save)]).is_none());
        let busy = Some("Copying 40 files, 2 minutes remaining");
        assert!(find(&[button("Cancel", busy)]).is_none());
        // The window's own close button is not a pop-up.
        assert!(find(&[button("Close", None)]).is_none());
    }
}
