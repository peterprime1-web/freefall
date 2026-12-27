//! Tasks and their steps.
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Pending => "pending",
            State::Running => "running",
            State::Completed => "completed",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [
            State::Pending,
            State::Running,
            State::Completed,
            State::Failed,
            State::Cancelled,
        ]
        .into_iter()
        .find(|s| s.name() == name)
    }

    /// Finished for good: it never changes again.
    pub fn is_final(self) -> bool {
        matches!(self, State::Completed | State::Failed | State::Cancelled)
    }

    /// A running task goes back to pending only to wait for the user.
    pub fn can_become(self, next: State) -> bool {
        match self {
            State::Pending => matches!(next, State::Running | State::Failed | State::Cancelled),
            State::Running => next != State::Running,
            _ => false,
        }
    }
}

/// Everything a task step can do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Write, analyse or work something out with the model.
    Think,
    /// The same, looking things up on the web.
    Search,
    /// Open an installed app.
    Open,
    /// Save the latest text as a new file in Documents\Primus.
    Save,
    /// Work with files in the allowed folders, through the file assistant.
    Files,
    /// Click and type in an open app, through computer control.
    Control,
    /// Look at the results so far and add any further steps needed.
    More,
    /// Say the detail to the user.
    Remind,
}

impl Action {
    const ALL: [(Action, &'static str); 8] = [
        (Action::Think, "think"),
        (Action::Search, "search"),
        (Action::Open, "open"),
        (Action::Save, "save"),
        (Action::Files, "files"),
        (Action::Control, "control"),
        (Action::More, "more"),
        (Action::Remind, "remind"),
    ];

    pub fn name(self) -> &'static str {
        Self::ALL.iter().find(|a| a.0 == self).map_or("", |a| a.1)
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.iter().find(|a| a.1 == name).map(|a| a.0)
    }

    /// Whether the step's output is text a later step can use.
    pub fn writes(self) -> bool {
        matches!(self, Action::Think | Action::Search | Action::Files)
    }

    /// What the user is asked to allow before this runs, if anything.
    /// Whatever touches the desktop they are working on asks first.
    pub fn approval(self, detail: &str) -> Option<String> {
        match self {
            Action::Open => Some(format!("Allow Primus to open {detail}?")),
            Action::Control => Some(format!("Allow Primus to use your mouse and keyboard for: {detail}?")),
            // The file assistant asks before it changes anything.
            Action::Think | Action::Search | Action::Save | Action::Files | Action::More | Action::Remind => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub action: Action,
    /// What to work out, the app to open, or the file name.
    pub detail: String,
    /// Set once the step has been done.
    pub output: Option<String>,
}

impl Step {
    pub fn new(action: Action, detail: impl Into<String>) -> Self {
        Self {
            action,
            detail: detail.into(),
            output: None,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({"action":self.action.name(),"detail":self.detail,"output":self.output})
    }

    pub fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            action: Action::parse(value["action"].as_str()?)?,
            detail: value["detail"].as_str()?.into(),
            output: value["output"].as_str().map(String::from),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Task {
    pub id: i64,
    pub description: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub state: State,
    /// 0 to 100.
    pub progress: u8,
    /// What it is doing now.
    pub note: String,
    pub steps: Vec<Step>,
    pub result: Option<String>,
    pub error: Option<String>,
    /// Why a pending task is held until the user says so.
    pub waiting: Option<String>,
    /// Not to start before this time.
    pub run_at: Option<i64>,
    pub daily: bool,
}

impl Task {
    pub fn become_(&mut self, next: State) -> Result<(), String> {
        if !self.state.can_become(next) {
            return Err(format!("A {} task cannot become {}.", self.state.name(), next.name()));
        }
        self.state = next;
        self.waiting = None;
        Ok(())
    }

    pub fn fail(&mut self, why: impl Into<String>) -> Result<(), String> {
        self.become_(State::Failed)?;
        self.error = Some(why.into());
        self.note.clear();
        Ok(())
    }

    pub fn next_step(&self) -> Option<usize> {
        self.steps.iter().position(|s| s.output.is_none())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id":self.id,
            "description":self.description,
            "created":self.created_at,
            "updated":self.updated_at,
            "state":self.state.name(),
            "progress":self.progress,
            "note":self.note,
            "steps":self.steps.iter().map(Step::to_json).collect::<Vec<_>>(),
            "result":self.result,
            "error":self.error,
            "waiting":self.waiting,
            "runAt":self.run_at,
            "daily":self.daily,
        })
    }
}

/// The instruction in a message that asks for a background task, such as
/// "task: ..." or "in the background, ...". Only these openings count, so an
/// ordinary message is never turned into one.
pub fn from_request(text: &str) -> Option<String> {
    const OPENINGS: [&str; 11] = [
        "background task:",
        "new task:",
        "task:",
        "add a task to ",
        "create a task to ",
        "start a task to ",
        "new task to ",
        "in the background,",
        "in the background ",
        "as a background task,",
        "remind me ",
    ];
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    let start = ["hey primus, ", "primus, ", "please ", "can you ", "could you "]
        .iter()
        .find(|p| lower.starts_with(**p))
        .map_or(0, |p| p.len());
    let rest = &lower[start..];
    let opening = OPENINGS.iter().find(|o| rest.starts_with(**o))?;
    // A reminder keeps its opening, so it is known for one.
    let from = if *opening == "remind me " {
        start
    } else {
        start + opening.len()
    };
    let task = trimmed[from..].trim();
    (!task.is_empty()).then(|| task.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_move_only_forward() {
        use State::*;
        assert!(Pending.can_become(Running));
        assert!(Pending.can_become(Cancelled));
        assert!(!Pending.can_become(Completed));
        assert!(Running.can_become(Completed));
        assert!(Running.can_become(Pending));
        for done in [Completed, Failed, Cancelled] {
            assert!(done.is_final());
            for next in [Pending, Running, Completed, Failed, Cancelled] {
                assert!(!done.can_become(next));
            }
            assert_eq!(State::parse(done.name()), Some(done));
        }
    }

    #[test]
    fn only_plain_openings_make_a_task() {
        assert_eq!(from_request("Task: Write a poem").as_deref(), Some("Write a poem"));
        assert_eq!(
            from_request("in the background, research solar panels").as_deref(),
            Some("research solar panels")
        );
        assert_eq!(
            from_request("Can you add a task to plan my week").as_deref(),
            Some("plan my week")
        );
        assert_eq!(
            from_request("Remind me to stretch at 5pm").as_deref(),
            Some("Remind me to stretch at 5pm")
        );
        for ordinary in [
            "What is playing in the background?",
            "What is a task?",
            "task:",
            "Tell me about multitasking",
        ] {
            assert_eq!(from_request(ordinary), None, "{ordinary}");
        }
    }
}
