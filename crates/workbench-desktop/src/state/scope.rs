//! Per-project scope rules and the labels they give history rows.

use gpui_kit::*;
use workbench_core::{
    ExchangeSummary, ProjectId, ScopeKind, ScopeLabel, ScopeRule, ScopeRuleId, ScopeRules,
};

use super::{AppState, ToastLevel};

/// Scope rules of the open project and the last refusal.
#[derive(Default)]
pub(crate) struct ScopeState {
    /// Rules of the project they were read from. Labels are shown only
    /// while that project is the open one.
    pub(crate) rules: Option<(ProjectId, ScopeRules)>,
    pub(crate) load_error: Option<String>,
    /// Refusal of the last add, change or remove.
    pub(crate) error: Option<String>,
}

impl ScopeState {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

impl AppState {
    /// Rules of the open project, if they were read for it.
    pub fn active_scope_rules(&self) -> Option<&ScopeRules> {
        let open = self.core.project_info()?;
        match &self.scope.rules {
            Some((id, rules)) if *id == open.id => Some(rules),
            _ => None,
        }
    }

    /// The rules in display order.
    pub fn scope_rule_list(&self) -> Vec<ScopeRule> {
        self.active_scope_rules()
            .map(|rules| rules.rules().to_vec())
            .unwrap_or_default()
    }

    /// Label of a history summary, or `None` while rules are unavailable.
    pub fn scope_label(&self, summary: &ExchangeSummary) -> Option<ScopeLabel> {
        self.active_scope_rules()
            .map(|rules| rules.classify_summary(summary))
    }

    /// Reads the open project's rules, or clears them when none is open.
    pub(crate) fn load_scope_rules(&mut self) {
        let Some(id) = self.core.project_info().map(|info| info.id.clone()) else {
            self.scope.rules = None;
            self.scope.load_error = None;
            return;
        };
        match self.core.scope_rules() {
            Ok(rules) => {
                self.scope.rules = Some((id, rules));
                self.scope.load_error = None;
            }
            Err(err) => {
                self.scope.rules = None;
                self.scope.load_error = Some(format!("Could not read scope rules: {err}"));
            }
        }
        self.share_scope();
    }

    fn scope_project(&mut self) -> Option<ProjectId> {
        let id = self.scope.rules.as_ref().map(|(id, _)| id.clone());
        if id.is_none() {
            self.scope.error = Some(
                self.scope
                    .load_error
                    .clone()
                    .unwrap_or_else(|| "Open a project to set scope rules.".to_string()),
            );
        }
        id
    }

    /// Adds a rule. Returns whether it was saved; a refusal is kept in
    /// `scope.error`.
    pub fn add_scope_rule(
        &mut self,
        kind: ScopeKind,
        pattern: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(project) = self.scope_project() else {
            cx.notify();
            return false;
        };
        let result = self.core.add_scope_rule(&project, kind, pattern);
        self.finish_scope_change(result.map(|_| ()), cx)
    }

    pub fn update_scope_rule(
        &mut self,
        id: ScopeRuleId,
        kind: ScopeKind,
        pattern: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(project) = self.scope_project() else {
            cx.notify();
            return false;
        };
        let result = self.core.update_scope_rule(&project, id, kind, pattern);
        self.finish_scope_change(result.map(|_| ()), cx)
    }

    pub fn remove_scope_rule(&mut self, id: ScopeRuleId, cx: &mut Context<Self>) -> bool {
        let Some(project) = self.scope_project() else {
            cx.notify();
            return false;
        };
        let result = self.core.remove_scope_rule(&project, id);
        self.finish_scope_change(result, cx)
    }

    fn finish_scope_change(
        &mut self,
        result: Result<(), workbench_core::ScopeError>,
        cx: &mut Context<Self>,
    ) -> bool {
        let ok = match result {
            Ok(()) => {
                self.scope.error = None;
                true
            }
            Err(err) => {
                self.scope.error = Some(err.to_string());
                false
            }
        };
        self.refresh(cx);
        if ok {
            let message = self.status.clone();
            self.toast(ToastLevel::Success, message, cx);
        }
        ok
    }
}
