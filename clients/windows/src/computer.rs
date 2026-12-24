//! Typed, bounded computer plans. Gemini's text is parsed into this allowlist
//! before any UI Automation or input backend can be called.
use freefall_client_core::{privacy::TargetBinding, protocol::AxElement};
use serde_json::Value;

const MAX_STEPS: usize = 6;
const MAX_TYPE_CHARS: usize = 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepAction {
    Press,
    Focus,
    Type(String),
    Scroll { direction: Scroll, notches: u8 },
    Key(Key),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scroll {
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Tab,
    Escape,
    Enter,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub element: u32,
    pub action: StepAction,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub summary: String,
    pub steps: Vec<Step>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ControlPermission {
    target: Option<TargetBinding>,
}

impl ControlPermission {
    pub fn grant(&mut self, target: TargetBinding) {
        self.target = Some(target);
    }
    pub fn revoke(&mut self) {
        self.target = None;
    }
    pub fn authorizes(&self, target: TargetBinding) -> bool {
        self.target == Some(target)
    }
    pub fn is_active(&self) -> bool {
        self.target.is_some()
    }
}

fn text(v: &Value, key: &str, max: usize) -> Result<String, String> {
    let s = v[key]
        .as_str()
        .ok_or_else(|| format!("computer plan has no valid {key}"))?;
    let s = s.trim();
    if s.is_empty() || s.chars().count() > max {
        return Err(format!("computer plan has invalid {key}"));
    }
    Ok(s.into())
}

fn element(id: u32, elements: &[AxElement]) -> Result<&AxElement, String> {
    let matches: Vec<_> = elements.iter().filter(|e| e.n == Some(id)).collect();
    match matches.as_slice() {
        [e] => Ok(*e),
        [] => Err(format!("computer plan refers to missing UI element {id}")),
        _ => Err(format!("computer plan refers to ambiguous UI element {id}")),
    }
}

fn consequential(e: &AxElement) -> bool {
    let label = [e.title.as_deref(), e.label.as_deref(), e.id.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    [
        "send",
        "submit",
        "purchase",
        "buy",
        "delete",
        "remove",
        "install",
        "overwrite",
        "save",
        "pay",
    ]
    .iter()
    .any(|word| label.split(|c: char| !c.is_alphanumeric()).any(|part| part == *word))
}

/// Reject arbitrary or malformed model output. Element references are valid
/// only when they identify exactly one item in the inspected target table.
pub fn parse_plan(raw: &str, elements: &[AxElement]) -> Result<Plan, String> {
    let value: Value =
        serde_json::from_str(raw).map_err(|_| "Gemini returned an invalid computer plan.".to_string())?;
    let summary = text(&value, "summary", 240)?;
    let rows = value["steps"].as_array().ok_or("computer plan has no steps")?;
    if rows.is_empty() || rows.len() > MAX_STEPS {
        return Err(format!("computer plan must contain 1 to {MAX_STEPS} steps"));
    }
    let mut steps = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row["element"]
            .as_u64()
            .filter(|n| *n <= u32::MAX as u64)
            .ok_or("computer plan has an invalid element id")? as u32;
        let target = element(id, elements)?;
        if target.enabled == Some(false) {
            return Err(format!("UI element {id} is disabled"));
        }
        if target
            .title
            .as_deref()
            .or(target.label.as_deref())
            .or(target.id.as_deref())
            .is_none()
        {
            return Err(format!(
                "UI element {id} has no accessible label; Primus will not guess."
            ));
        }
        let action_name = row["action"].as_str().ok_or("computer plan has an invalid action")?;
        let action = match action_name {
            "press"
                if matches!(
                    target.role.as_str(),
                    "button" | "link" | "menuitem" | "tab" | "checkbox" | "radio" | "combobox"
                ) =>
            {
                StepAction::Press
            }
            "focus" if matches!(target.role.as_str(), "field" | "combobox" | "document") => StepAction::Focus,
            "type" if matches!(target.role.as_str(), "field" | "combobox") => {
                StepAction::Type(text(row, "text", MAX_TYPE_CHARS)?)
            }
            "scroll" if matches!(target.role.as_str(), "document" | "group" | "text" | "row") => {
                let direction = match row["direction"].as_str() {
                    Some("up") => Scroll::Up,
                    Some("down") => Scroll::Down,
                    _ => return Err("computer plan has an invalid scroll direction".into()),
                };
                let notches = row["notches"]
                    .as_u64()
                    .filter(|n| (1..=3).contains(n))
                    .ok_or("computer plan has an invalid scroll amount")? as u8;
                StepAction::Scroll { direction, notches }
            }
            "key" => {
                let key = match row["key"].as_str() {
                    Some("tab") => Key::Tab,
                    Some("escape") => Key::Escape,
                    Some("enter") => Key::Enter,
                    _ => return Err("computer plan requested a keyboard key outside the allowlist".into()),
                };
                StepAction::Key(key)
            }
            _ => {
                return Err(format!(
                    "computer plan requested unsupported action {action_name:?} for {}",
                    target.role
                ));
            }
        };
        steps.push(Step {
            element: id,
            action,
            reason: text(row, "reason", 160)?,
        });
    }
    Ok(Plan { summary, steps })
}

pub fn consequential_step(step: &Step, elements: &[AxElement]) -> bool {
    matches!(&step.action, StepAction::Key(Key::Enter)) || element(step.element, elements).is_ok_and(consequential)
}

/// Finds the open window a request is about, from app names and window titles
/// alone, so no app is inspected just to search it. `apps` is
/// (window, title, executable). Only a single best match is returned.
pub fn pick_target(instruction: &str, apps: &[(isize, String, String)]) -> Result<isize, String> {
    const COMMON: &[&str] = &[
        "the", "and", "for", "with", "this", "that", "app", "application", "window", "open", "click", "press", "type",
        "into", "scroll", "down", "new", "tab", "file", "button", "please", "can", "you", "search", "my", "exe",
    ];
    let words = |s: &str| -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() >= 3 && !COMMON.contains(w))
            .map(String::from)
            .collect()
    };
    let asked = words(instruction);
    let said = |w: &str| asked.iter().any(|a| a == w);
    let scored: Vec<(usize, isize, &str)> = apps
        .iter()
        .map(|(window, title, exe)| {
            let exe_name = exe.to_lowercase();
            let stem = exe_name.strip_suffix(".exe").unwrap_or(&exe_name);
            let spoken: &[&str] = match stem {
                "msedge" => &["edge", "browser"],
                "chrome" | "firefox" | "brave" => &["browser"],
                "winword" => &["word"],
                "powerpnt" => &["powerpoint"],
                "code" => &["vscode", "code"],
                _ => &[],
            };
            let named = said(stem) || spoken.iter().any(|s| said(s));
            let in_title = words(title).into_iter().filter(|w| said(w)).count();
            (usize::from(named) * 100 + in_title, *window, title.as_str())
        })
        .collect();
    let best = scored.iter().map(|s| s.0).max().unwrap_or(0);
    let top: Vec<_> = scored.iter().filter(|s| best > 0 && s.0 == best).collect();
    match top.as_slice() {
        [one] => Ok(one.1),
        [] => Err("I couldn't tell which open app you mean. Name it in your request, or pick it from the list.".into()),
        many => Err(format!(
            "More than one window matches: {}. Add part of the title, or pick one from the list.",
            many.iter().map(|m| m.2).collect::<Vec<_>>().join("; ")
        )),
    }
}

/// Rebind a planned element against a fresh UIA read. Duplicate matches are
/// rejected even if one happens to have a convenient table number.
pub fn find_revalidated_element(original: &AxElement, current: &[AxElement]) -> Result<AxElement, String> {
    let found: Vec<_> = current
        .iter()
        .filter(|e| {
            e.role == original.role
                && e.title == original.title
                && e.label == original.label
                && e.placeholder == original.placeholder
                && e.id == original.id
                && (e.x - original.x).abs() <= 1
                && (e.y - original.y).abs() <= 1
                && (e.w - original.w).abs() <= 1
                && (e.h - original.h).abs() <= 1
        })
        .collect();
    match found.as_slice() {
        [element] => Ok((*element).clone()),
        [] => Err("The planned control moved or disappeared; Primus stopped instead of guessing.".into()),
        _ => Err("The planned control is ambiguous; Primus stopped instead of guessing.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(n: u32, role: &str, title: &str) -> AxElement {
        AxElement {
            n: Some(n),
            role: role.into(),
            title: Some(title.into()),
            enabled: None,
            ..Default::default()
        }
    }
    #[test]
    fn accepts_only_typed_actions_for_matching_element_roles() {
        let elements = [el(1, "button", "Continue")];
        let plan = parse_plan(
            r#"{"summary":"Continue","steps":[{"element":1,"action":"press","reason":"User asked"}]}"#,
            &elements,
        )
        .unwrap();
        assert_eq!(plan.steps[0].action, StepAction::Press);
        assert!(
            parse_plan(
                r#"{"summary":"Run","steps":[{"element":1,"action":"command","value":"format c:","reason":"bad"}]}"#,
                &elements
            )
            .is_err()
        );
    }
    #[test]
    fn missing_duplicate_and_disabled_targets_are_rejected() {
        assert!(
            parse_plan(
                r#"{"summary":"X","steps":[{"element":2,"action":"press","reason":"x"}]}"#,
                &[el(1, "button", "Go")]
            )
            .is_err()
        );
        assert!(
            parse_plan(
                r#"{"summary":"X","steps":[{"element":1,"action":"press","reason":"x"}]}"#,
                &[el(1, "button", "Go"), el(1, "button", "Go")]
            )
            .is_err()
        );
        let mut disabled = el(1, "button", "Go");
        disabled.enabled = Some(false);
        assert!(
            parse_plan(
                r#"{"summary":"X","steps":[{"element":1,"action":"press","reason":"x"}]}"#,
                &[disabled]
            )
            .is_err()
        );
    }
    #[test]
    fn revalidation_rejects_moved_or_ambiguous_controls() {
        let original = el(1, "button", "Continue");
        assert!(find_revalidated_element(&original, &[el(2, "button", "Continue")]).is_ok());
        let mut moved = el(2, "button", "Continue");
        moved.x = 100;
        assert!(find_revalidated_element(&original, &[moved]).is_err());
        assert!(
            find_revalidated_element(&original, &[el(2, "button", "Continue"), el(3, "button", "Continue")]).is_err()
        );
    }
    #[test]
    fn consequential_controls_and_enter_require_a_second_confirmation() {
        let elements = [el(1, "button", "Submit form"), el(2, "field", "Search")];
        let plan=parse_plan(r#"{"summary":"Submit","steps":[{"element":1,"action":"press","reason":"Submit"},{"element":2,"action":"key","key":"enter","reason":"Submit"}]}"#,&elements).unwrap();
        assert!(plan.steps.iter().all(|s| consequential_step(s, &elements)));
    }
    #[test]
    fn the_target_app_is_found_from_the_request_or_asked_about() {
        let app = |w, t: &str, e: &str| (w, t.to_string(), e.to_string());
        let apps = [
            app(1, "Untitled - Notepad", "notepad.exe"),
            app(2, "Inbox - Google Chrome", "chrome.exe"),
            app(3, "News - Google Chrome", "chrome.exe"),
        ];
        assert_eq!(pick_target("type hello in Notepad", &apps), Ok(1));
        assert_eq!(pick_target("open the inbox in chrome", &apps), Ok(2));
        assert!(pick_target("scroll down in chrome", &apps).is_err());
        assert!(pick_target("click the button", &apps).is_err());
    }
    #[test]
    fn control_grants_are_target_scoped_and_revocable() {
        let a = TargetBinding { pid: 1, start_time: 2 };
        let b = TargetBinding { pid: 1, start_time: 3 };
        let mut permission = ControlPermission::default();
        assert!(!permission.authorizes(a));
        permission.grant(a);
        assert!(permission.authorizes(a));
        assert!(!permission.authorizes(b));
        permission.revoke();
        assert!(!permission.authorizes(a));
    }
}
