//! The registry of everything a task can do: what the model is told about each
//! tool, what it needs, and when a follow-up step may use it.
use super::model::Action;

/// What a computer can offer a task right now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Available {
    /// At least one folder is allowed.
    pub folders: bool,
    pub web: bool,
    pub screen: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Needs {
    Nothing,
    Folders,
    Web,
    Screen,
}

pub struct Tool {
    pub action: Action,
    /// What it does and what `detail` must hold.
    pub description: &'static str,
    pub needs: Needs,
    /// Whether a step added after reading things may use it. Those that may
    /// not could let text found on the way steer the computer.
    pub follow_up: bool,
}

const fn tool(action: Action, needs: Needs, follow_up: bool, description: &'static str) -> Tool {
    Tool {
        action,
        description,
        needs,
        follow_up,
    }
}

pub const TOOLS: [Tool; 13] = [
    tool(
        Action::Think,
        Needs::Nothing,
        true,
        "write, analyse, decide or summarise. detail says what.",
    ),
    tool(
        Action::Search,
        Needs::Web,
        true,
        "like think, but looks on the web. detail says what to find.",
    ),
    tool(
        Action::Save,
        Needs::Nothing,
        true,
        "save the latest written text as a new file in Documents\\Primus. detail is only a file name ending in .txt or .md.",
    ),
    tool(
        Action::List,
        Needs::Folders,
        true,
        "list the files of a project folder. detail is only the folder's name or path.",
    ),
    tool(
        Action::Grep,
        Needs::Folders,
        true,
        "find text in a project. detail is \"folder :: text to find\".",
    ),
    tool(
        Action::Read,
        Needs::Folders,
        true,
        "read one text or code file. detail is only its path, starting with the project folder's name.",
    ),
    tool(
        Action::Edit,
        Needs::Folders,
        true,
        "change one place in an existing file. detail is \"file path :: what to change and why\". The user sees and approves the exact change.",
    ),
    tool(
        Action::Test,
        Needs::Folders,
        true,
        "run a project's tests. detail is only the project folder. The user approves the command.",
    ),
    tool(
        Action::Files,
        Needs::Folders,
        false,
        "find, summarise, create, organise, move, rename or delete documents and other files. detail is the whole request in plain words. The user confirms changes.",
    ),
    tool(
        Action::Screen,
        Needs::Screen,
        false,
        "look at the screen once. detail is the question to answer about it. The user approves it.",
    ),
    tool(
        Action::Open,
        Needs::Nothing,
        false,
        "open an installed app. detail is only the app's name.",
    ),
    tool(
        Action::Control,
        Needs::Nothing,
        false,
        "click and type in an app (including a web browser). detail says which app and exactly what to do. The user approves it.",
    ),
    tool(
        Action::More,
        Needs::Nothing,
        false,
        "after looking at things, decide what further steps are needed. Use it whenever that cannot be known yet. detail says what to decide.",
    ),
];

impl Available {
    pub fn has(self, needs: Needs) -> bool {
        match needs {
            Needs::Nothing => true,
            Needs::Folders => self.folders,
            Needs::Web => self.web,
            Needs::Screen => self.screen,
        }
    }
}

pub fn find(action: Action) -> Option<&'static Tool> {
    TOOLS.iter().find(|t| t.action == action)
}

/// The tools the model is told about.
pub fn describe(available: Available, follow_up: bool, private_read: bool) -> String {
    TOOLS
        .iter()
        .filter(|t| available.has(t.needs) && (!follow_up || t.follow_up))
        // Once files have been read, nothing may be sent to a web search.
        .filter(|t| !(follow_up && private_read && t.action == Action::Search))
        .map(|t| format!("- {}: {}\n", t.action.name(), t.description))
        .collect()
}
