//! "Play me a video": understood on this computer, without a model. Also the
//! list of file types Primus may open: media and documents, never a program,
//! script or shortcut.

use super::search::Query;
use std::path::Path;

pub const VIDEO: &[&str] = &["mp4", "mkv", "mov", "avi", "webm", "wmv", "m4v", "mpg", "mpeg", "3gp"];
pub const AUDIO: &[&str] = &["mp3", "wav", "m4a", "flac", "ogg", "aac", "wma", "opus"];
pub const IMAGE: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "bmp", "heic"];
const DOCUMENT: &[&str] = &[
    "pdf", "txt", "md", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "csv", "odt", "ods", "odp", "rtf",
];

/// Whether opening this file only shows or plays it.
pub fn openable(path: &Path) -> bool {
    let ext = super::search::extension(path);
    [VIDEO, AUDIO, IMAGE, DOCUMENT]
        .iter()
        .any(|list| list.contains(&ext.as_str()))
}

fn list(extensions: &[&str]) -> Vec<String> {
    extensions.iter().map(|e| e.to_string()).collect()
}

/// The extensions a kind of file has, for "video", "song", "photo" and so on.
pub fn of_kind(word: &str) -> Option<Vec<String>> {
    match word {
        "video" | "videos" | "movie" | "movies" | "film" | "films" | "clip" | "clips" => Some(list(VIDEO)),
        "song" | "songs" | "music" | "audio" | "track" | "tracks" => Some(list(AUDIO)),
        "photo" | "photos" | "picture" | "pictures" | "image" | "images" | "pic" | "pics" => Some(list(IMAGE)),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Which {
    /// The newest that fits.
    Best,
    /// Counting from zero in the list shown last time.
    Number(usize),
    Next,
}

#[derive(Clone, Debug)]
pub struct Play {
    pub query: Query,
    pub which: Which,
    /// A kind was named ("a video"), so this is surely about a file.
    pub kind_named: bool,
}

/// A request to play or look at something of the user's. None for anything
/// else, including things to be played on a website.
pub fn request(text: &str) -> Option<Play> {
    let lower = text.to_lowercase();
    let mut words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    while words
        .first()
        .is_some_and(|w| ["please", "can", "could", "you", "hey", "primus", "okay", "ok"].contains(w))
    {
        words.remove(0);
    }
    let verb = *words.first()?;
    words.remove(0);
    let playing = ["play", "watch"].contains(&verb);
    if !playing && !["open", "show"].contains(&verb) {
        return None;
    }
    const ELSEWHERE: &[&str] = &["youtube", "spotify", "netflix", "online", "browser", "website", "game"];
    if words.iter().any(|w| ELSEWHERE.contains(w)) {
        return None;
    }
    let mut query = Query::default();
    let mut which = Which::Best;
    // "… from my downloads folder"
    if let Some(at) = words.iter().rposition(|w| ["from", "in", "inside"].contains(w)) {
        let folder: Vec<&str> = words[at + 1..]
            .iter()
            .copied()
            .filter(|w| !["my", "the", "folder"].contains(w))
            .collect();
        if let [one] = folder[..] {
            query.folder = Some(one.to_string());
            words.truncate(at);
        }
    }
    let mut kind_named = false;
    let mut names = Vec::new();
    for word in words {
        if let Some(extensions) = of_kind(word) {
            query.extensions = extensions;
            kind_named = true;
            continue;
        }
        match word {
            "first" => which = Which::Number(0),
            "second" => which = Which::Number(1),
            "third" => which = Which::Number(2),
            "fourth" => which = Which::Number(3),
            "fifth" => which = Which::Number(4),
            "next" | "another" | "different" => which = Which::Next,
            "a" | "an" | "the" | "my" | "me" | "some" | "any" | "one" | "file" | "files" | "please" | "for" | "of"
            | "that" | "this" | "it" | "latest" | "newest" | "recent" | "last" | "random" | "up" | "now" | "us"
            | "called" | "named" => {}
            other => names.push(other.to_string()),
        }
    }
    query.name = names;
    // "open my report" is for the model; "open a video" and "play x" are not.
    if !playing && !kind_named {
        return None;
    }
    if query.name.is_empty() && !kind_named && which == Which::Best {
        return None;
    }
    if query.extensions.is_empty() {
        query.extensions = list(VIDEO).into_iter().chain(list(AUDIO)).collect();
    }
    Some(Play {
        query,
        which,
        kind_named,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playing_a_video_is_understood_without_a_model() {
        let play = request("Can you play me a video file").unwrap();
        assert!(play.kind_named && play.query.name.is_empty());
        assert!(play.query.extensions.contains(&"mp4".to_string()));
        let song = request("play the song Essence from my Music folder").unwrap();
        assert_eq!(song.query.name, ["essence"]);
        assert_eq!(song.query.folder.as_deref(), Some("music"));
        assert_eq!(request("play the next one").unwrap().which, Which::Next);
        assert_eq!(request("watch the second video").unwrap().which, Which::Number(1));
    }

    #[test]
    fn other_requests_are_left_alone() {
        for text in [
            "play a game with me",
            "play music on spotify",
            "open my report",
            "what is a video codec",
        ] {
            assert!(request(text).is_none(), "{text}");
        }
    }

    #[test]
    fn programs_and_scripts_are_never_opened() {
        for name in [
            "a.exe", "a.bat", "a.lnk", "a.ps1", "a.msi", "a.js", "a.vbs", "a.docm", "a.html", "a",
        ] {
            assert!(!openable(Path::new(name)), "{name}");
        }
        assert!(openable(Path::new("Holiday.MP4")));
    }
}
