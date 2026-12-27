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
}

impl Action {
    pub fn name(self) -> &'static str {
        match self {
            Action::Think => "think",
            Action::Search => "search",
            Action::Open => "open",
            Action::Save => "save",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [Action::Think, Action::Search, Action::Open, Action::Save]
            .into_iter()
            .find(|a| a.name() == name)
    }

    /// What the user is asked to allow before this runs, if anything.
    /// Whatever touches the desktop they are working on asks first.
    pub fn approval(self, detail: &str) -> Option<String> {
        match self {
            Action::Open => Some(format!("Allow Primus to open {detail}?")),
            Action::Think | Action::Search | Action::Save => None,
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
        })
    }
}

/// The instruction in a message that asks for a background task, such as
/// "task: ..." or "in the background, ...". Only these openings count, so an
/// ordinary message is never turned into one.
pub fn from_request(text: &str) -> Option<String> {
    const OPENINGS: [&str; 10] = [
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
    ];
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    let start = ["hey primus, ", "primus, ", "please ", "can you ", "could you "]
        .iter()
        .find(|p| lower.starts_with(**p))
        .map_or(0, |p| p.len());
    let rest = &lower[start..];
    let opening = OPENINGS.iter().find(|o| rest.starts_with(**o))?;
    let task = trimmed[start + opening.len()..].trim();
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
