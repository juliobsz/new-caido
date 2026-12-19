//! Replay and Environment pages: sends through the engine to a local
//! origin, Send to Replay, cURL import, variables, the inspector and
//! persistence.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};

use gpui_kit::component::WindowExt as _;
use gpui_kit::test::{TestAppContextExt, TestWindowExt};
use gpui_kit::{AppContext as _, Entity, TestAppContext};

use super::{WAIT, open, open_fixture, render, show};
use crate::pages::PageId;
use crate::pages::environment::EnvironmentPage;
use crate::pages::replay::ReplayPage;
use crate::state::StartupProject;
use crate::state::replay::{SendOutcome, SessionNotice};
use crate::state::send_to::ExchangeAction;
use crate::test_support::Fixture;
use crate::widgets::target_bar::TargetSpec;

/// A local HTTP origin answering every request with `respond(request)`.
pub(crate) struct Origin {
    pub(crate) addr: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Origin {
    pub(crate) fn start(respond: fn(&str) -> String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind origin");
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut data = Vec::new();
                let mut buf = [0u8; 4096];
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&data);
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let length = text[..head_end]
                            .lines()
                            .find_map(|l| {
                                let (n, v) = l.split_once(':')?;
                                n.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        if data.len() >= head_end + 4 + length {
                            break;
                        }
                    }
                }
                let request = String::from_utf8_lossy(&data).into_owned();
                let response = respond(&request);
                seen.lock().unwrap().push(request);
                let _ = stream.write_all(response.as_bytes());
            }
        });
        Self { addr, requests }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

pub(crate) fn json_ok(request: &str) -> String {
    let body = format!(
        "{{\"ok\":true,\"path\":\"{}\"}}",
        request.split_whitespace().nth(1).unwrap_or("/")
    );
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: sid=s3cr3t; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn redirect_then_ok(request: &str) -> String {
    if request.starts_with("GET /start ") {
        "HTTP/1.1 302 Found\r\nLocation: /final?from=start\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
    } else {
        json_ok(request)
    }
}

async fn created_project(cx: &mut TestAppContext, name: &str) -> (super::Ui, Fixture) {
    let fixture = Fixture::empty(name);
    let ui = open(cx, Some(StartupProject::Create(fixture.path.clone())));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| state.read(cx).project_open())
        .await;
    (ui, fixture)
}

fn replay_page(ui: &super::Ui, cx: &mut TestAppContext) -> Entity<ReplayPage> {
    show(ui, cx, PageId::Replay);
    ui.shell.read_with(cx, |shell, _| {
        shell
            .page_view(PageId::Replay)
            .expect("replay page built")
            .clone()
            .downcast::<ReplayPage>()
            .expect("replay page view")
    })
}

/// Creates a session aimed at `origin` with `request` (LF line endings).
fn session_for(
    ui: &super::Ui,
    cx: &mut TestAppContext,
    origin: SocketAddr,
    request: &str,
) -> String {
    let id = ui.state.update(cx, |s, cx| {
        let id = s.replay_new_session(cx);
        s.replay_set_target(
            &id,
            TargetSpec {
                tls: false,
                host: origin.ip().to_string(),
                port: origin.port().to_string(),
                sni: String::new(),
            },
            cx,
        );
        s.replay_replace_request(&id, request.to_string(), cx);
        id
    });
    render(ui, cx);
    id
}

async fn wait_for_sends(ui: &super::Ui, cx: &mut TestAppContext, id: &str, n: usize) {
    let (state, id) = (ui.state.clone(), id.to_string());
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let replay = &state.read(cx).replay;
        !replay.is_sending(&id) && replay.session(&id).is_some_and(|s| s.history.len() == n)
    })
    .await;
}

#[gpui_kit::test]
async fn send_reaches_a_local_origin_and_shows_the_response(cx: &mut TestAppContext) {
    let origin = Origin::start(json_ok);
    let (ui, _fixture) = created_project(cx, "replay-send").await;
    let page = replay_page(&ui, cx);
    let id = session_for(
        &ui,
        cx,
        origin.addr,
        "POST /api/items HTTP/1.1\nHost: shop.test\nContent-Type: application/json\nContent-Length: 1\n\n{\"name\":\"x\"}",
    );

    // Cmd/Ctrl+Enter in the request editor sends once.
    let editor = page.read_with(cx, |p, cx| {
        p.views[&id].request.read(cx).raw_state().clone()
    });
    cx.update_window(ui.window, |_, window, cx| {
        editor.update(cx, |e, cx| e.focus(window, cx));
    })
    .unwrap();
    super::press(&ui, cx, crate::secondary!("enter"));
    wait_for_sends(&ui, cx, &id, 1).await;
    render(&ui, cx);

    let requests = origin.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].starts_with("POST /api/items HTTP/1.1\r\nHost: shop.test\r\n"));
    // Auto Content-Length fixed the declared length.
    assert!(
        requests[0].contains("Content-Length: 12\r\n"),
        "{}",
        requests[0]
    );
    assert!(requests[0].ends_with("{\"name\":\"x\"}"));

    let exchange = ui.state.read_with(cx, |s, _| {
        let entry = s.replay.shown_entry(&id).unwrap().1.clone();
        match entry.outcome {
            SendOutcome::Response { exchange_id, .. } => exchange_id,
            other => panic!("expected a response: {other:?}"),
        }
    });
    assert!(exchange.is_some(), "the engine recorded the exchange");
    page.read_with(cx, |p, cx| {
        let response = p.views[&id].response.read(cx);
        let message = response.message().expect("response shown");
        assert_eq!(message.start_line, "HTTP/1.1 200 OK");
        assert_eq!(message.header("content-type"), Some("application/json"));
        assert!(
            response
                .pretty_text(cx)
                .contains("\"path\": \"/api/items\"")
        );
    });

    // History navigation: a second send, then back to the first.
    ui.state.update(cx, |s, cx| {
        s.replay_replace_request(&id, "GET /second HTTP/1.1\nHost: shop.test\n\n".into(), cx);
        s.replay_send(&id, cx);
    });
    wait_for_sends(&ui, cx, &id, 2).await;
    ui.state.update(cx, |s, cx| s.replay_step(&id, -1, cx));
    render(&ui, cx);
    ui.state.read_with(cx, |s, _| {
        let (ix, entry) = s.replay.shown_entry(&id).unwrap();
        assert_eq!(ix, 0);
        assert!(entry.request.starts_with("POST /api/items"));
        assert!(
            s.replay
                .session(&id)
                .unwrap()
                .request
                .starts_with("POST /api/items")
        );
    });
    page.read_with(cx, |p, cx| {
        let text = p.views[&id].request.read(cx).raw_text(cx);
        assert!(text.starts_with("POST /api/items"), "{text}");
    });
}

#[gpui_kit::test]
async fn connection_errors_show_inline_and_redirects_and_cookies_follow(cx: &mut TestAppContext) {
    let (ui, _fixture) = created_project(cx, "replay-errors").await;
    let _page = replay_page(&ui, cx);
    // Nothing listens on a just-closed port.
    let closed = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let id = session_for(&ui, cx, closed, "GET / HTTP/1.1\nHost: a\n\n");
    ui.state.update(cx, |s, cx| s.replay_send(&id, cx));
    wait_for_sends(&ui, cx, &id, 1).await;
    ui.state.read_with(cx, |s, _| {
        let entry = s.replay.shown_entry(&id).unwrap().1;
        assert!(
            matches!(&entry.outcome, SendOutcome::Failed { kind, .. } if *kind == crate::state::replay::FailureKind::Connect),
            "{:?}",
            entry.outcome
        );
    });

    // Follow a redirect client-side and carry the cookie jar.
    let origin = Origin::start(redirect_then_ok);
    let id = session_for(&ui, cx, origin.addr, "GET /start HTTP/1.1\nHost: a\n\n");
    ui.state.update(cx, |s, cx| {
        let mut settings = s.replay.session(&id).unwrap().settings;
        settings.follow_redirects = true;
        settings.cookie_jar = true;
        s.replay_set_settings(&id, settings, cx);
        s.replay_send(&id, cx);
    });
    wait_for_sends(&ui, cx, &id, 1).await;
    ui.state.read_with(cx, |s, _| {
        let entry = s.replay.shown_entry(&id).unwrap().1;
        assert_eq!(entry.redirects.len(), 1);
        assert_eq!(entry.redirects[0].status, 302);
        assert_eq!(entry.outcome.status(), Some(200));
        assert!(entry.url.ends_with("/final?from=start"), "{}", entry.url);
    });
    ui.state.update(cx, |s, cx| s.replay_send(&id, cx));
    wait_for_sends(&ui, cx, &id, 2).await;
    let requests = origin.requests();
    assert_eq!(requests.len(), 4, "{requests:?}");
    assert!(requests[1].starts_with("GET /final?from=start "));
    // The second send carries the cookie the first response set.
    assert!(
        requests[2].contains("Cookie: sid=s3cr3t\r\n"),
        "{}",
        requests[2]
    );
}

#[gpui_kit::test]
async fn send_to_from_history_opens_a_session_with_the_target(cx: &mut TestAppContext) {
    let fixture = Fixture::new("replay-send-to", 4);
    let ui = open_fixture(cx, &fixture, 4 + super::DEMO_ROWS).await;
    let id = ui.state.read_with(cx, |s, _| s.history_row(1).unwrap().id);
    ui.state.update(cx, |s, cx| {
        s.run_exchange_action(id, ExchangeAction::SendTo(PageId::Replay), cx)
    });
    let shell = ui.shell.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        shell.read(cx).active() == PageId::Replay
    })
    .await;
    render(&ui, cx);
    let page = replay_page(&ui, cx);
    let sid = ui.state.read_with(cx, |s, _| {
        assert!(s.inbox.items(PageId::Replay).is_empty(), "inbox drained");
        let session = s.replay.active().expect("a session opened");
        assert_eq!(session.target.host, "shop.example.test");
        assert!(session.target.tls);
        assert_eq!(session.target.port, "443");
        assert_eq!(session.name, "POST /api/login");
        assert_eq!(session.origin_exchange_id, Some(id.as_i64()));
        assert!(session.request.starts_with("POST /api/login HTTP/1.1\n"));
        session.id.clone()
    });
    page.read_with(cx, |p, cx| {
        let editor = p.views[&sid].request.read(cx);
        assert_eq!(
            editor.message().unwrap().start_line,
            "POST /api/login HTTP/1.1"
        );
        assert_eq!(editor.tab(), crate::widgets::message_editor::EditorTab::Raw);
        assert!(
            editor
                .raw_text(cx)
                .contains("Content-Type: application/json")
        );
    });
}

#[gpui_kit::test]
async fn curl_import_creates_a_session_and_reports_errors(cx: &mut TestAppContext) {
    let (ui, _fixture) = created_project(cx, "replay-curl").await;
    let _page = replay_page(&ui, cx);
    let err = ui
        .state
        .update(cx, |s, cx| {
            s.replay_import_curl("curl 'https://a.test/x", cx)
        })
        .unwrap_err();
    assert!(err.message.contains("column"), "{err:?}");
    assert!(err.range.is_some());
    let id = ui
        .state
        .update(cx, |s, cx| {
            s.replay_import_curl(
                "curl -X POST 'https://api.example.test:8443/v1/items?x=1' -H 'X-Token: abc' --data 'a=1&b=2' -L",
                cx,
            )
        })
        .expect("imports");
    ui.state.read_with(cx, |s, _| {
        let session = s.replay.session(&id).unwrap();
        assert_eq!(
            (
                session.target.tls,
                session.target.host.as_str(),
                session.target.port.as_str()
            ),
            (true, "api.example.test", "8443")
        );
        assert!(session.settings.follow_redirects);
        assert!(
            session.request.starts_with("POST /v1/items?x=1 HTTP/1.1\n"),
            "{}",
            session.request
        );
        assert!(session.request.contains("X-Token: abc\n"));
        assert!(session.request.ends_with("a=1&b=2"));
        // Copy as cURL round-trips through the parser.
        let command = s.replay_curl_command(&id).unwrap();
        let again = workbench_core::tools::curl::parse_curl(&command).unwrap();
        assert_eq!(again.target.host, "api.example.test");
        assert!(String::from_utf8_lossy(&again.raw).contains("X-Token: abc"));
    });
    // The dialog opens from the page.
    cx.update_window(ui.window, |_, window, cx| {
        crate::pages::replay::dialogs::open_curl_import(window, cx)
    })
    .unwrap();
    render(&ui, cx);
    assert!(
        cx.update_window(ui.window, |_, window, cx| window.has_active_dialog(cx))
            .unwrap()
    );
}

#[gpui_kit::test]
async fn variables_substitute_at_send_and_unknown_ones_block_it(cx: &mut TestAppContext) {
    let origin = Origin::start(json_ok);
    let (ui, _fixture) = created_project(cx, "replay-env").await;
    show(&ui, cx, PageId::Environment);
    ui.state.update(cx, |s, cx| {
        let env = s.env_add("dev", cx);
        s.env_set_active(Some(&env), cx);
        s.env_add_variable(&env, cx);
        s.env_set_variable(
            &env,
            0,
            workbench_core::tools::env::Variable {
                name: "token".into(),
                value: "abc123".into(),
                secret: true,
            },
            cx,
        );
    });
    render(&ui, cx);
    let env_page = ui.shell.read_with(cx, |s, _| {
        s.page_view(PageId::Environment)
            .unwrap()
            .clone()
            .downcast::<EnvironmentPage>()
            .unwrap()
    });
    env_page.read_with(cx, |p, cx| {
        let table = p.table.read(cx);
        assert_eq!(table.delegate().rows.len(), 1);
        let row = &table.delegate().rows[0];
        assert_eq!(row.name.read(cx).value().as_ref(), "token");
        assert!(
            row.value.read(cx).presentation().is_masked(),
            "secrets are masked"
        );
    });

    let _page = replay_page(&ui, cx);
    let id = session_for(
        &ui,
        cx,
        origin.addr,
        "GET /?t={{token}}&u={{missing}} HTTP/1.1\nHost: a\nX-Id: {{$uuid}}\n\n",
    );
    ui.state.update(cx, |s, cx| s.replay_send(&id, cx));
    ui.state.read_with(cx, |s, _| {
        let notice = s.replay.runtime(&id).unwrap().notice.clone();
        assert_eq!(
            notice,
            Some(SessionNotice::UnknownVariables(vec!["missing".into()]))
        );
        assert!(!s.replay.is_sending(&id));
    });
    render(&ui, cx);
    assert!(origin.requests().is_empty(), "nothing is sent");

    ui.state.update(cx, |s, cx| {
        s.env_put("missing", "now-known", false, cx);
        s.replay_send(&id, cx);
    });
    wait_for_sends(&ui, cx, &id, 1).await;
    let requests = origin.requests();
    assert!(
        requests[0].starts_with("GET /?t=abc123&u=now-known HTTP/1.1\r\n"),
        "{}",
        requests[0]
    );
    assert!(!requests[0].contains("{{$uuid}}"));
    // The stored request keeps the references.
    ui.state.read_with(cx, |s, _| {
        assert!(s.replay.session(&id).unwrap().request.contains("{{token}}"));
    });
}

#[gpui_kit::test]
async fn inspector_edits_change_the_request(cx: &mut TestAppContext) {
    let (ui, _fixture) = created_project(cx, "replay-inspector").await;
    let page = replay_page(&ui, cx);
    let id = ui.state.update(cx, |s, cx| {
        let id = s.replay_new_session(cx);
        s.replay_replace_request(
            &id,
            "POST /search?q=old HTTP/1.1\nHost: a.test\nContent-Type: application/json\nContent-Length: 17\n\n{\"user\":{\"id\":1}}".into(),
            cx,
        );
        id
    });
    // Cmd/Ctrl+I from the request editor opens the inspector.
    let editor = page.read_with(cx, |p, cx| {
        p.views[&id].request.read(cx).raw_state().clone()
    });
    cx.update_window(ui.window, |_, window, cx| {
        editor.update(cx, |e, cx| e.focus(window, cx));
    })
    .unwrap();
    super::press(&ui, cx, crate::secondary!("i"));
    render(&ui, cx);
    assert!(page.read_with(cx, |p, _| p.inspector_open));
    let inspector = page.read_with(cx, |p, _| p.views[&id].inspector.clone());
    let (query, json) = inspector.read_with(cx, |i, _| {
        let names: Vec<_> = i
            .fields()
            .map(|f| (format!("{:?}", f.kind), f.name.clone()))
            .collect();
        assert!(names.contains(&("Query".into(), "q".into())), "{names:?}");
        assert!(
            names.contains(&("Json".into(), "/user/id".into())),
            "{names:?}"
        );
        (
            i.input_for("q").expect("q input"),
            i.input_for("/user/id").expect("json input"),
        )
    });
    // Type a new value into the query parameter field.
    cx.update_window(ui.window, |_, window, cx| {
        query.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
    })
    .unwrap();
    cx.update_window(ui.window, |_, window, cx| window.input("new value&x", cx))
        .unwrap();
    render(&ui, cx);
    cx.update_window(ui.window, |_, window, cx| {
        json.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
    })
    .unwrap();
    cx.update_window(ui.window, |_, window, cx| window.input("4242", cx))
        .unwrap();
    render(&ui, cx);
    let request = ui
        .state
        .read_with(cx, |s, _| s.replay.session(&id).unwrap().request.clone());
    assert!(
        request.starts_with("POST /search?q=new%20value%26x HTTP/1.1\n"),
        "{request}"
    );
    assert!(request.ends_with("{\"user\":{\"id\":4242}}"), "{request}");
    assert!(request.contains("Content-Length: 20\n"), "{request}");
    page.read_with(cx, |p, cx| {
        assert_eq!(p.views[&id].request.read(cx).raw_text(cx), request);
    });
}

#[gpui_kit::test]
async fn sessions_and_history_persist_across_project_reopen(cx: &mut TestAppContext) {
    let origin = Origin::start(json_ok);
    let (ui, fixture) = created_project(cx, "replay-persist").await;
    let _page = replay_page(&ui, cx);
    let id = session_for(&ui, cx, origin.addr, "GET /kept HTTP/1.1\nHost: a\n\n");
    ui.state.update(cx, |s, cx| {
        s.replay_rename(&id, "Kept session", cx);
        let c = s.replay_new_collection("Auth", cx);
        s.replay_move_to_collection(&id, Some(&c), cx);
        s.replay_send(&id, cx);
    });
    wait_for_sends(&ui, cx, &id, 1).await;
    let other = ui.state.update(cx, |s, cx| {
        let other = s.replay_new_session(cx);
        s.replay_close_tab(&other, cx);
        s.env_add("prod", cx);
        other
    });

    ui.state.update(cx, |s, cx| s.close_project(cx));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        !s.project_open() && !s.project_busy()
    })
    .await;
    ui.state
        .read_with(cx, |s, _| assert!(s.replay.sessions.is_empty()));
    ui.state
        .update(cx, |s, cx| s.open_project(&fixture.path, cx));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        s.project_open() && !s.project_busy()
    })
    .await;
    ui.state.read_with(cx, |s, _| {
        let replay = &s.replay;
        assert_eq!(replay.sessions.len(), 2);
        let kept = replay.session(&id).expect("session kept");
        assert_eq!(kept.name, "Kept session");
        assert_eq!(kept.request, "GET /kept HTTP/1.1\nHost: a\n\n");
        assert_eq!(kept.target.port, origin.addr.port().to_string());
        assert_eq!(kept.history.len(), 1);
        assert_eq!(kept.history[0].outcome.status(), Some(200));
        let collection = kept.collection.as_deref().unwrap();
        assert_eq!(replay.collection_name(collection), Some("Auth"));
        assert_eq!(replay.workspace.open, vec![id.clone()]);
        assert!(replay.session(&other).is_some());
        assert_eq!(s.environment.names(), vec!["prod".to_string()]);
    });
    // The page shows the restored session.
    let page = replay_page(&ui, cx);
    render(&ui, cx);
    page.read_with(cx, |p, cx| {
        let view = &p.views[&id];
        assert_eq!(
            view.request.read(cx).raw_text(cx),
            "GET /kept HTTP/1.1\nHost: a\n\n"
        );
        assert_eq!(
            view.response.read(cx).message().unwrap().start_line,
            "HTTP/1.1 200 OK"
        );
    });
}
