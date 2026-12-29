//! Match & Replace rules of the open project and their live hook.
//!
//! The page edits `set` as a draft. Every change is validated: a valid set is
//! applied and saved, an invalid one keeps the last valid rules running and
//! says what to fix in `error`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui_kit::*;
use workbench_core::EngineHandle;
use workbench_core::rules::{
    self, Matcher, PreviewResult, RULES_COLLECTION, RULES_DOCUMENT, Rule, RuleActivity,
    RuleOperation, RulePart, RuleSet, RuleSetHook, ValidationError,
};

use super::AppState;

static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
pub(crate) struct MatchReplaceState {
    pub set: RuleSet,
    pub hook: Option<Arc<RuleSetHook>>,
    /// Engine the hook is registered on; a retired one needs a new hook.
    engine: Option<EngineHandle>,
    pub error: Option<ValidationError>,
    /// Rule shown in the editor.
    pub selected: usize,
    /// Changes when the editor must reload its inputs. Never repeats, so a
    /// page that outlives a project cannot keep the text of its rules.
    pub revision: u64,
}

impl MatchReplaceState {
    pub(crate) fn select(&mut self, index: usize) {
        self.selected = index.min(self.set.rules.len().saturating_sub(1));
        self.revision = NEXT_REVISION.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn activity(&self, rule: &Rule) -> RuleActivity {
        self.hook
            .as_ref()
            .map(|hook| hook.activity(&rule.id))
            .unwrap_or_default()
    }
}

impl AppState {
    pub(crate) fn ensure_match_replace(&mut self) -> Option<Arc<RuleSetHook>> {
        if self
            .match_replace
            .engine
            .as_ref()
            .is_none_or(EngineHandle::is_stopped)
        {
            let engine: EngineHandle = self.engine()?;
            let set = engine
                .tool_store()
                .get::<RuleSet>(RULES_COLLECTION, RULES_DOCUMENT)
                .ok()
                .flatten()
                .unwrap_or_default();
            let (_, hook) = engine.register_match_replace(set.clone()).ok()?;
            if let Some(rules) = self.active_scope_rules() {
                hook.set_scope(rules.clone());
            }
            self.match_replace.set = set;
            self.match_replace.error = None;
            self.match_replace.engine = Some(engine);
            self.match_replace.hook = Some(hook);
            self.match_replace.select(self.match_replace.selected);
        }
        self.match_replace.hook.clone()
    }

    pub(crate) fn add_match_rule(&mut self, cx: &mut Context<Self>) {
        if self.ensure_match_replace().is_none() {
            return;
        }
        let rule = Rule {
            id: super::automation::new_doc_id("rule"),
            name: "New rule".into(),
            enabled: true,
            part: RulePart::RequestHeader,
            matcher: Matcher::Literal(String::new()),
            operation: RuleOperation::Replace(String::new()),
            case_insensitive: false,
            condition: None,
        };
        self.match_replace.set.rules.push(rule);
        self.match_replace.select(usize::MAX);
        self.persist_match_rules(cx);
    }

    pub(crate) fn toggle_match_rule(&mut self, index: usize, cx: &mut Context<Self>) {
        self.edit_match_rule(index, cx, |rule| rule.enabled = !rule.enabled);
    }

    /// Changes one rule from the page's inputs.
    pub(crate) fn edit_match_rule(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut Rule),
    ) {
        let Some(rule) = self.match_replace.set.rules.get_mut(index) else {
            return;
        };
        let before = rule.clone();
        edit(rule);
        if *rule != before {
            self.persist_match_rules(cx);
        }
    }

    /// Moves a rule up or down; rules apply in list order.
    pub(crate) fn move_match_rule(&mut self, index: usize, up: bool, cx: &mut Context<Self>) {
        let rules = &mut self.match_replace.set.rules;
        let to = if up {
            index.checked_sub(1)
        } else {
            Some(index + 1)
        };
        let Some(to) = to.filter(|to| *to < rules.len() && index < rules.len()) else {
            return;
        };
        rules.swap(index, to);
        self.match_replace.select(to);
        self.persist_match_rules(cx);
    }

    #[cfg(test)]
    pub(crate) fn update_match_rule(&mut self, index: usize, rule: Rule, cx: &mut Context<Self>) {
        if let Some(slot) = self.match_replace.set.rules.get_mut(index) {
            *slot = rule;
            self.persist_match_rules(cx);
        }
    }

    pub(crate) fn delete_match_rule(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.match_replace.set.rules.len() {
            self.match_replace.set.rules.remove(index);
            let selected = self.match_replace.selected;
            self.match_replace
                .select(selected - usize::from(selected > index));
        }
        self.persist_match_rules(cx);
    }

    pub(crate) fn load_match_presets(&mut self, cx: &mut Context<Self>) {
        if self.ensure_match_replace().is_none() {
            return;
        }
        for preset in workbench_core::rules::RuleSet::presets() {
            if !self
                .match_replace
                .set
                .rules
                .iter()
                .any(|rule| rule.id == preset.id)
            {
                self.match_replace.set.rules.push(preset);
            }
        }
        // Shows a rule in the editor if there was none.
        self.match_replace.select(self.match_replace.selected);
        self.persist_match_rules(cx);
    }

    /// What the enabled rules do to a sample message.
    pub(crate) fn preview_match_rules(
        &self,
        sample: &str,
    ) -> Result<PreviewResult, ValidationError> {
        let scope = self.active_scope_rules().cloned().unwrap_or_default();
        rules::preview(&self.match_replace.set, sample.as_bytes(), &scope)
    }

    fn persist_match_rules(&mut self, cx: &mut Context<Self>) {
        if let Some(hook) = self.ensure_match_replace() {
            self.match_replace.error = hook
                .replace(self.match_replace.set.clone())
                .and_then(|()| {
                    let saved = match self.engine() {
                        Some(engine) => hook.save(&engine.tool_store()).map_err(|e| e.to_string()),
                        None => Err("the project is busy".into()),
                    };
                    saved.map_err(|message| ValidationError {
                        rule_id: None,
                        field: "Could not save the rules".into(),
                        message,
                    })
                })
                .err();
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::MatchReplaceState;

    #[test]
    fn a_new_project_never_repeats_an_editor_revision() {
        let (mut old, mut new) = (MatchReplaceState::default(), MatchReplaceState::default());
        old.select(0);
        new.select(0);
        assert_ne!(old.revision, new.revision);
    }
}
