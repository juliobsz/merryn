//! Per-project state of the testing tools, one field per `state/<tool>.rs`.

use gpui_kit::Context;

use super::AppState;

#[derive(Default)]
#[allow(dead_code)] // Fields are read once their tools are built.
pub(crate) struct ToolStates {
    pub(crate) automate: super::automate::AutomateState,
    pub(crate) active_scan: super::active_scan::ActiveScanState,
    pub(crate) discovery: super::discovery::DiscoveryState,
    pub(crate) authorization: super::authorization::AuthorizationState,
    pub(crate) sequencer: super::sequencer::SequencerState,
    pub(crate) oast: super::oast::OastState,
    pub(crate) api_testing: super::api_testing::ApiTestingState,
    pub(crate) dom_testing: super::dom_testing::DomTestingState,
    pub(crate) poc: super::poc::PocState,
    pub(crate) converter: super::converter::ConverterState,
    pub(crate) minimizer: super::minimizer::MinimizerState,
    pub(crate) collaboration: super::collaboration::CollaborationState,
}

impl AppState {
    /// Loads every tool's stored state after a project opens.
    pub(super) fn load_tools(&mut self, cx: &mut Context<Self>) {
        self.load_automate(cx);
        self.load_active_scan(cx);
        self.load_discovery(cx);
        self.load_authorization(cx);
        self.load_sequencer(cx);
        self.load_oast(cx);
        self.load_api_testing(cx);
        self.load_dom_testing(cx);
        self.load_poc(cx);
        self.load_converter(cx);
        self.load_collaboration(cx);
    }
}
