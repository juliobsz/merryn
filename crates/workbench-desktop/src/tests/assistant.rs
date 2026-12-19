use super::*;
use crate::pages::assistant::{AssistantPage, QuickAction};
use crate::pages::settings::{SettingsPage, SettingsTab};
use crate::shell::{keymap, theme};
use crate::state::assistant::{COLLECTION, Entry, Phase, ToolOutcome};
use crate::state::profiles::Section;
use serde_json::json;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};

pub(crate) fn fake_provider(request: &str) -> String {
    let response = if request.starts_with("POST /v1/chat/completions ") {
        json!({"choices":[{"message":{"role":"assistant","content":"Local compatible reply"}}]})
    } else if request.contains("\"tool_result\"") {
        let reply = if request.contains("user declined") {
            "I skipped the lookup."
        } else {
            "**Login succeeded.** The server returned `200 OK` and set a session cookie.\n\n\
             - The cookie uses `HttpOnly` and `Secure`.\n\
             - The response also contains a token. Treat both as credentials."
        };
        json!({"content":[{"type":"text","text":reply}]})
    } else {
        json!({"content":[
            {"type":"text","text":"I can check recent requests for other calls to this endpoint."},
            {"type":"tool_use","id":"read-1","name":"list_exchanges",
             "input":{"limit":5,"filter":"req.host eq shop.example.test"}}
        ]})
    }
    .to_string();
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
        response.len()
    )
}

pub(crate) fn setup_provider(
    s: &mut AppState,
    addr: SocketAddr,
    cx: &mut gpui_kit::Context<AppState>,
) {
    s.edit_assistant_settings(cx, |a| a.base_url = format!("http://{addr}"));
    s.save_assistant_key("fixture-provider-key", cx);
    s.set_tool_permission(
        "list_exchanges",
        workbench_core::assistant::Permission::Ask,
        cx,
    );
    let id = s.history_row(1).unwrap().id;
    s.run_exchange_action(id, ExchangeAction::SendTo(PageId::Assistant), cx);
}

async fn wait_state(ui: &Ui, cx: &mut TestAppContext, done: impl Fn(&AppState) -> bool + 'static) {
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| done(state.read(cx)))
        .await;
    render(ui, cx);
}

#[gpui_kit::test]
async fn chat_previews_redacted_traffic_and_resolves_once(cx: &mut TestAppContext) {
    let fixture = Fixture::new("assistant", 3);
    let ui = open_fixture(cx, &fixture, 3 + DEMO_ROWS).await;
    let provider = replay::Origin::start(fake_provider);
    ui.state
        .update(cx, |s, cx| setup_provider(s, provider.addr, cx));
    wait_state(&ui, cx, |s| s.assistant.selected_item().is_some()).await;
    let page = tool_page::<AssistantPage>(&ui, cx, PageId::Assistant);
    page.update(cx, |p, cx| p.quick_action(QuickAction::Explain, cx));
    wait_state(&ui, cx, |s| matches!(s.assistant.phase, Phase::Review(_))).await;
    let body = ui.state.read_with(cx, |s, _| {
        let Phase::Review(p) = &s.assistant.phase else {
            panic!()
        };
        assert!(p.body.contains("[redacted]") && !p.body.contains("session=7f3a9c2e"));
        assert!(!p.body.contains("fixture-provider-key"));
        assert!(
            !serde_json::to_string(&s.settings.data)
                .unwrap()
                .contains("fixture-provider-key")
        );
        p.body.clone()
    });
    assert!(provider.requests().is_empty());
    ui.state.update(cx, |s, cx| s.assistant_confirm(cx));
    wait_state(&ui, cx, |s| matches!(s.assistant.phase, Phase::Approval(_))).await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("x-api-key: fixture-provider-key"));
    assert_eq!(requests[0].split_once("\r\n\r\n").unwrap().1, body);
    ui.state.update(cx, |s, cx| s.assistant_resolve(true, cx));
    wait_state(&ui, cx, |s| !s.assistant.busy()).await;
    assert_eq!(provider.requests().len(), 2);
    ui.state.update(cx, |s, cx| {
        assert!(matches!(
            s.assistant.transcript(),
            [
                Entry::User { .. },
                Entry::Assistant { .. },
                Entry::Tool { outcome: ToolOutcome::Approved, .. },
                Entry::Assistant { text }
            ] if text.contains("200 OK")
        ));
        let docs = s.core.tool_store().unwrap().list_raw(COLLECTION).unwrap();
        assert_eq!(docs.len(), 1);
        assert!(!docs[0].json.contains("fixture-provider-key"));
        s.load_assistant();
        assert_eq!(s.assistant.transcript().len(), 4);
        s.assistant_send(
            crate::state::assistant::Prompt::Text("Follow up".into()),
            true,
            cx,
        );
    });
    wait_state(&ui, cx, |s| matches!(s.assistant.phase, Phase::Review(_))).await;
    ui.state.update(cx, |s, cx| {
        s.assistant_cancel_review(cx);
        s.assistant_new_conversation(cx);
    });
    cx.update_window(ui.window, |_, w, cx| {
        page.update(cx, |p, cx| {
            assert_eq!(p.composer.read(cx).value().as_ref(), "Follow up");
            p.send(false, w, cx)
        })
    })
    .unwrap();
    wait_state(&ui, cx, |s| matches!(s.assistant.phase, Phase::Review(_))).await;
    ui.state.update(cx, |s, cx| s.assistant_confirm(cx));
    wait_state(&ui, cx, |s| matches!(s.assistant.phase, Phase::Approval(_))).await;
    ui.state.update(cx, |s, cx| s.assistant_resolve(false, cx));
    wait_state(&ui, cx, |s| !s.assistant.busy()).await;
    ui.state.read_with(cx, |s, _| {
        assert!(matches!(
            s.assistant.transcript().last(),
            Some(Entry::Assistant { text }) if text.contains("skipped")
        ));
    });
}

fn api_request(addr: SocketAddr, token: &str, mcp: bool) -> String {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (route, body) = if mcp {
        (
            "POST /mcp",
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        )
    } else {
        ("GET /project", "")
    };
    write!(
        stream,
        "{route} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

#[gpui_kit::test]
async fn integrations_authenticate_and_rotate_in_place(cx: &mut TestAppContext) {
    let fixture = Fixture::new("integrations", 1);
    let ui = open_fixture(cx, &fixture, 1 + DEMO_ROWS).await;
    let page = tool_page::<SettingsPage>(&ui, cx, PageId::Settings);
    page.update(cx, |p, cx| {
        p.tab = SettingsTab::Integrations;
        cx.notify()
    });
    let token = ui.state.update(cx, |s, cx| {
        s.set_api_bind("0.0.0.0:0", cx);
        s.start_api(cx);
        assert!(s.integrations.error.is_some());
        s.set_api_bind("127.0.0.1:0", cx);
        s.start_api(cx);
        s.api_token().unwrap()
    });
    wait_state(&ui, cx, |s| s.integrations.addr().is_some()).await;
    let addr = ui
        .state
        .read_with(cx, |s, _| s.integrations.addr().unwrap());
    assert!(api_request(addr, &token, false).starts_with("HTTP/1.1 200"));
    assert!(api_request(addr, &token, true).contains("list_exchanges"));
    let new_token = ui.state.update(cx, |s, cx| {
        s.regenerate_api_token(cx);
        s.api_token().unwrap()
    });
    assert!(api_request(addr, &token, false).starts_with("HTTP/1.1 401"));
    assert!(api_request(addr, &new_token, false).starts_with("HTTP/1.1 200"));
    ui.state.update(cx, |s, cx| s.stop_api(cx));
    wait_state(&ui, cx, move |s| {
        s.integrations.addr().is_none() && TcpStream::connect(addr).is_err()
    })
    .await;
}

#[gpui_kit::test]
async fn shortcuts_record_conflicts_and_apply_live(cx: &mut TestAppContext) {
    let ui = open(cx, None);
    let page = tool_page::<SettingsPage>(&ui, cx, PageId::Settings);
    cx.update_window(ui.window, |_, w, cx| {
        page.update(cx, |p, cx| {
            p.tab = SettingsTab::Shortcuts;
            p.record("page.ai-assistant".into(), w, cx);
        })
    })
    .unwrap();
    render(&ui, cx);
    let key = crate::secondary!("2");
    press(&ui, cx, key);
    assert_eq!(ui.shell.read_with(cx, |s, _| s.active()), PageId::Settings);
    page.update(cx, |p, cx| {
        assert_eq!(p.candidate.as_deref(), Some(key));
        assert_eq!(
            keymap::conflicts(&Default::default(), key, "page.ai-assistant").len(),
            1
        );
        p.confirm_key(cx);
    });
    render(&ui, cx);
    press(&ui, cx, key);
    assert_eq!(ui.shell.read_with(cx, |s, _| s.active()), PageId::Assistant);
}

#[gpui_kit::test]
async fn settings_change_theme_and_custom_primary(cx: &mut TestAppContext) {
    let ui = open(cx, None);
    show(&ui, cx, PageId::Settings);
    cx.update_window(ui.window, |_, w, cx| {
        let old = cx.theme().background;
        theme::edit(Some(w), cx, |s| {
            s.theme = ThemePreference::Light;
            s.theme_family = "nord".into();
            s.accent = Some("#123456".into());
        });
        assert_ne!(cx.theme().background, old);
        assert_eq!(
            cx.theme().primary,
            gpui_kit::Hsla::from(gpui_kit::rgb(0x123456))
        );
        theme::set(ThemePreference::System, Some(w), cx);
        assert_eq!(
            ui.state.read(cx).settings.data.theme,
            ThemePreference::System
        );
    })
    .unwrap();
    render(&ui, cx);
}

#[gpui_kit::test]
async fn profiles_preview_apply_and_reject_invalid_updates(cx: &mut TestAppContext) {
    let f = Fixture::decorated("profile", 1);
    let ui = open_fixture(cx, &f, 1 + DEMO_ROWS).await;
    let page = tool_page::<SettingsPage>(&ui, cx, PageId::Settings);
    page.update(cx, |p, cx| {
        p.tab = SettingsTab::Profiles;
        cx.notify()
    });
    let path = f.dir.join("profile.json");
    ui.state.update(cx, |s, cx| {
        s.env_put("token", "kept-secret", true, cx);
        s.env_put("host", "original", false, cx);
        s.settings.data.accent = Some("#123456".into());
        s.add_script(workbench_core::automation::script::ScriptKind::Filter, cx);
        s.ensure_match_replace().unwrap();
        s.load_match_presets(cx);
        s.settings.data.shortcuts.insert(
            "page.replay".into(),
            vec![crate::secondary!("4").to_owned()],
        );
        let engine = s.engine().unwrap();
        let mut proxy = engine.settings();
        proxy.pass_through = vec!["cdn.example.test".into()];
        engine.set_settings(proxy).unwrap();
        s.export_profile_to(&path, cx);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("kept-secret"));
        assert!(text.contains("Filter script"));
        s.settings.data.shortcuts.clear();
        engine.set_settings(Default::default()).unwrap();
        s.delete_script(0, cx);
        s.delete_match_rule(0, cx);
        s.remove_scope_rule(s.scope_rule_list()[0].id, cx);
        s.env_put("host", "edited", false, cx);
        s.settings.data.accent = None;
        s.preview_profile_import(&path, cx);
        let plan = s.profiles.plan.as_ref().unwrap();
        assert_eq!(plan.include.len(), 7);
        assert!(plan.include.contains(&Section::Appearance));
        assert!(plan.include.contains(&Section::Environments));
        assert!(s.settings.data.accent.is_none());
    });
    render(&ui, cx);
    ui.state.update(cx, |s, cx| {
        s.apply_profile_import(None, cx);
        assert_eq!(s.settings.data.accent.as_deref(), Some("#123456"));
        assert_eq!(
            s.environment.envs.lookup(None, "host").unwrap().value,
            "original"
        );
        assert_eq!(
            s.environment.envs.lookup(None, "token").unwrap().value,
            "kept-secret"
        );
        assert_eq!(
            s.engine().unwrap().settings().pass_through,
            ["cdn.example.test"]
        );
        assert_eq!(s.automation.scripts.store.scripts.len(), 1);
        assert_eq!(
            s.settings.data.shortcuts["page.replay"],
            [crate::secondary!("4")]
        );
        assert_eq!(
            s.match_replace.set.rules.len(),
            workbench_core::rules::RuleSet::presets().len()
        );
        let original_scope = s.core.scope_rules().unwrap();
        let mut invalid = s.export_profile();
        invalid.proxy.as_mut().unwrap().pass_through = vec!["bad*host".into()];
        invalid.scope = Some(vec![]);
        invalid.appearance.as_mut().unwrap().accent = None;
        std::fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
        s.preview_profile_import(&path, cx);
        s.apply_profile_import(None, cx);
        assert!(s.profiles.error.is_some());
        assert_eq!(s.scope_rule_list().len(), 3);
        assert_eq!(
            s.core.scope_rules().unwrap().rules(),
            original_scope.rules()
        );
        assert_eq!(
            s.engine().unwrap().settings().pass_through,
            ["cdn.example.test"]
        );
        assert_eq!(s.settings.data.accent.as_deref(), Some("#123456"));
    });
}

#[gpui_kit::test]
async fn compatible_endpoint_and_quick_actions_use_project_context(cx: &mut TestAppContext) {
    let fixture = Fixture::new("compatible", 1);
    let ui = open_fixture(cx, &fixture, 1 + DEMO_ROWS).await;
    let provider = replay::Origin::start(fake_provider);
    ui.state.update(cx, |s, cx| {
        s.edit_assistant_settings(cx, |a| {
            a.provider = crate::settings::ProviderKind::OpenAi;
            a.base_url = format!("http://{}/v1", provider.addr);
            a.model = "local".into();
        });
        s.save_assistant_key("compatible-key", cx);
        s.run_exchange_action(
            s.history_row(1).unwrap().id,
            ExchangeAction::SendTo(PageId::Assistant),
            cx,
        );
    });
    wait_state(&ui, cx, |s| s.assistant.selected_item().is_some()).await;
    let page = tool_page::<AssistantPage>(&ui, cx, PageId::Assistant);
    page.update(cx, |p, cx| p.quick_action(QuickAction::Summarize, cx));
    wait_state(&ui, cx, |s| !matches!(s.assistant.phase, Phase::Preparing)).await;
    ui.state.update(cx, |s, cx| {
        assert!(
            matches!(&s.assistant.phase,Phase::Review(p) if p.body.contains("/api/login")),
            "{:?}",
            s.assistant.transcript()
        );
        s.assistant_cancel_review(cx);
    });
    cx.update_window(ui.window, |_, w, cx| {
        page.update(cx, |p, cx| {
            p.instruction
                .update(cx, |i, cx| i.set_value("Remove remember", w, cx));
            p.rewrite(w, cx);
        })
    })
    .unwrap();
    wait_state(&ui, cx, |s| matches!(s.assistant.phase, Phase::Review(_))).await;
    ui.state.update(cx, |s, cx| s.assistant_confirm(cx));
    wait_state(&ui, cx, |s| !s.assistant.busy()).await;
    ui.state.update(cx, |s, cx| {
        assert!(matches!(
            s.assistant.transcript().last(),
            Some(Entry::Assistant { text }) if text == "Local compatible reply"
        ));
        s.edit_assistant_settings(cx, |a| {
            a.base_url = "https://different.example.test/v1".into()
        });
        assert_eq!(s.assistant.key_present, Some(false));
    });
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("authorization: Bearer compatible-key"));
    assert!(requests[0].contains("Remove remember") && requests[0].contains("alice@example.test"));
}
