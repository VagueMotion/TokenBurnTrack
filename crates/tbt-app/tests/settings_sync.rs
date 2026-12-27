use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gpui::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext};
use tbt_app::collector_bridge::SyncSource;
use tbt_app::data::{self, DataSource, MockData, StoreData};
use tbt_app::pages::Page;
use tbt_app::server_sync::{CHECK_INTERVAL, ServerSync};
use tbt_app::workspace::{Shared, Workspace};
use tbt_collector::{Collector, CollectorConfig, Registry};
use tbt_core::PrivacyLevel;
use tbt_store::Store;
use tempfile::TempDir;

const PASSWORD: &str = "correct horse";

struct Server {
    url: String,
    log: Arc<Mutex<Vec<(String, String)>>>,
}

impl Server {
    fn start() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let shared = log.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                answer(stream.unwrap(), &shared).ok();
            }
        });
        Server { url, log }
    }

    fn calls(&self, path: &str) -> Vec<String> {
        let log = self.log.lock().unwrap();
        log.iter()
            .filter(|(p, _)| p.starts_with(&format!("/api/v1{path}")))
            .map(|(_, body)| body.clone())
            .collect()
    }
}

fn answer(stream: TcpStream, log: &Mutex<Vec<(String, String)>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let path = line.split(' ').nth(1).unwrap_or("/").to_owned();
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let Some((name, value)) = line.trim().split_once(": ") else {
            break;
        };
        if name.eq_ignore_ascii_case("content-length") {
            length = value.parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let body = String::from_utf8_lossy(&body).into_owned();
    let (status, reply) = match path.split('?').next().unwrap_or_default() {
        "/api/v1/info" => (200, r#"{"protocol":2,"setup_required":false}"#),
        "/api/v1/login" if !body.contains(&format!("\"{PASSWORD}\"")) => (
            401,
            r#"{"error":{"code":"bad_credentials","message":"no"}}"#,
        ),
        "/api/v1/login" => (200, r#"{"token":"tbts_test"}"#),
        "/api/v1/changes" => (
            200,
            r#"{"server_id":"one","records":[],"next":0,"has_more":false}"#,
        ),
        "/api/v1/logout" => (204, ""),
        _ => (404, "{}"),
    };
    log.lock().unwrap().push((path, body));
    write!(
        &stream,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )
}

const CERTIFICATE: &[u8] = b"cert";
const FINGERPRINT: &str = "06:29:84:32:E8:06:6B:29:E2:22:3B:CC:23:AA:95:04:\
    B5:6A:E5:08:FA:BF:34:35:50:88:69:B9:C3:19:0E:22";

fn start_untrusted() -> (String, Arc<Mutex<usize>>) {
    let message = |kind: u8, body: &[u8]| {
        let length = (body.len() as u32).to_be_bytes();
        [&[kind], &length[1..], body].concat()
    };
    let hello = [&[3, 3][..], &[7; 32], &[0, 0xC0, 0x2B, 0]].concat();
    let certificate = message(0, CERTIFICATE)[1..].to_vec();
    let key_exchange = [&[3, 0, 0x1D, 32][..], &[9; 32], &[4, 3, 0, 1, 0]].concat();
    let flight = [
        message(2, &hello),
        message(11, &message(0, &certificate)[1..]),
        message(12, &key_exchange),
        message(14, &[]),
    ]
    .concat();
    let record = [
        &[22, 3, 3][..],
        &(flight.len() as u16).to_be_bytes(),
        &flight,
    ]
    .concat();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    let connections = Arc::new(Mutex::new(0));
    let count = connections.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            *count.lock().unwrap() += 1;
            let mut head = [0; 5];
            stream.read_exact(&mut head).unwrap();
            let mut client_hello = vec![0; u16::from_be_bytes([head[3], head[4]]) as usize];
            stream.read_exact(&mut client_hello).unwrap();
            stream.write_all(&record).unwrap();
            stream.read_to_end(&mut Vec::new()).ok();
        }
    });
    (url, connections)
}

struct Pc {
    dir: TempDir,
}

impl Pc {
    fn new() -> Pc {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("data")).unwrap();
        let pc = Pc { dir };
        Store::open(&tbt_store::paths::db_path(&pc.data_dir())).unwrap();
        pc
    }

    fn data_dir(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("config.toml")
    }

    fn data(&self) -> Arc<dyn DataSource> {
        Arc::new(StoreData::from_data_dir(Some(self.data_dir())))
    }

    fn open(&self, cx: &mut TestAppContext) -> (Entity<ServerSync>, VisualTestContext) {
        open(self.data(), Some(self.config()), cx)
    }

    fn connect(&self, server: &Server) {
        tbt_sync::connect(
            &self.data_dir(),
            &server.url,
            "me",
            PASSWORD,
            "laptop",
            None,
        )
        .unwrap();
    }

    fn save(&self, interval: Option<u32>) {
        CollectorConfig {
            server_sync_interval_minutes: interval,
            ..CollectorConfig::default()
        }
        .save(&self.config())
        .unwrap();
    }
}

fn open(
    data: Arc<dyn DataSource>,
    config: Option<PathBuf>,
    cx: &mut TestAppContext,
) -> (Entity<ServerSync>, VisualTestContext) {
    cx.update(gpui_component::init);
    let shared = cx.update(|cx| Shared::new(data, SyncSource::Mock, config, cx));
    let sync = shared.server_sync().clone();
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            let view = cx.new(|cx| Workspace::with_shared(shared, Page::Settings, window, cx));
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        })
        .unwrap()
    });
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    draw(&mut cx);
    click(&mut cx, "settings-tab-Synchronization");
    (sync, cx)
}

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is drawn"));
    let at = gpui::point(
        bounds.center().x.min(bounds.left() + gpui::px(200.)),
        bounds.bottom() - gpui::px(8.),
    );
    cx.simulate_click(at, Modifiers::default());
    draw(cx);
}

fn fill(cx: &mut VisualTestContext, selector: &'static str, text: &str) {
    click(cx, selector);
    cx.simulate_input(text);
    draw(cx);
}

fn errors(sync: &Entity<ServerSync>, cx: &mut VisualTestContext) -> Vec<String> {
    sync.read_with(cx, |s, _| s.errors().cloned().collect())
}

#[gpui::test]
fn the_typed_password_reaches_the_server_and_is_cleared(cx: &mut TestAppContext) {
    let (server, pc) = (Server::start(), Pc::new());
    let (sync, mut cx) = pc.open(cx);
    fill(&mut cx, "sync-url", &server.url);
    fill(&mut cx, "sync-username", "me");
    fill(&mut cx, "sync-password", "wrong");
    click(&mut cx, "sync-connect");
    assert_eq!(errors(&sync, &mut cx), ["Wrong username or password."]);
    assert!(server.calls("/login")[0].contains("\"password\":\"wrong\""));

    fill(&mut cx, "sync-password", "x");
    click(&mut cx, "sync-connect");
    assert!(server.calls("/login")[1].contains("\"password\":\"wrongx\""));

    click(&mut cx, "sync-password");
    for _ in 0.."wrongx".len() {
        cx.simulate_keystrokes("backspace");
    }
    cx.simulate_input(PASSWORD);
    click(&mut cx, "sync-connect");
    assert!(server.calls("/login")[2].contains(&format!("\"password\":\"{PASSWORD}\"")));
    assert!(sync.read_with(&cx, |s, _| s.connected()));
    assert_eq!(server.calls("/changes").len(), 1);
    assert!(sync.read_with(&cx, |s, _| s.last_sync().is_some()));
    assert!(errors(&sync, &mut cx).is_empty());
    let saved = std::fs::read_to_string(pc.data_dir().join("sync_account.json")).unwrap();
    assert!(!saved.contains(PASSWORD));

    click(&mut cx, "sync-disconnect");
    assert_eq!(server.calls("/logout").len(), 1);
    assert!(!sync.read_with(&cx, |s, _| s.connected()));
    click(&mut cx, "sync-connect");
    assert_eq!(
        errors(&sync, &mut cx),
        ["Enter the username and the password."]
    );
    assert_eq!(server.calls("/login").len(), 3);
}

#[gpui::test]
fn an_unknown_certificate_must_be_trusted_first(cx: &mut TestAppContext) {
    let ((url, connections), pc) = (start_untrusted(), Pc::new());
    let (sync, mut cx) = pc.open(cx);
    let offered = |cx: &mut VisualTestContext| cx.debug_bounds("sync-untrusted").is_some();
    fill(&mut cx, "sync-url", &url);
    fill(&mut cx, "sync-username", "me");
    fill(&mut cx, "sync-password", PASSWORD);
    click(&mut cx, "sync-connect");
    assert!(offered(&mut cx));
    assert!(errors(&sync, &mut cx).is_empty());
    let fingerprint = sync.read_with(&cx, |s, _| s.untrusted().map(|u| u.fingerprint.clone()));
    assert_eq!(fingerprint.as_deref(), Some(FINGERPRINT));

    fill(&mut cx, "sync-url", "0");
    assert!(!offered(&mut cx));
    cx.simulate_keystrokes("backspace");
    click(&mut cx, "sync-connect");
    assert!(offered(&mut cx));
    assert_eq!(*connections.lock().unwrap(), 2);

    let changed = |cx: &mut VisualTestContext| cx.debug_bounds("sync-untrusted-changed").is_some();
    assert!(!changed(&mut cx));
    sync.update(&mut cx, |s, cx| {
        let [url, username, password, device] = [&url, "me", PASSWORD, "pc"].map(str::to_owned);
        s.connect(url, username, password, device, Some("AA".into()), cx);
    });
    draw(&mut cx);
    assert!(offered(&mut cx) && changed(&mut cx));

    click(&mut cx, "sync-trust");
    assert_eq!(*connections.lock().unwrap(), 4);
    assert!(!offered(&mut cx));
    assert!(errors(&sync, &mut cx)[0].contains("invalid peer certificate"));
    assert!(!sync.read_with(&cx, |s, _| s.connected()));
}

#[gpui::test]
fn the_interval_choice_switches_and_is_saved(cx: &mut TestAppContext) {
    let pc = Pc::new();
    let (_, mut cx) = pc.open(cx);
    assert!(cx.debug_bounds("sync-minutes").is_none());
    click(&mut cx, "sync-every");
    assert!(cx.debug_bounds("sync-minutes").is_some());
    click(&mut cx, "sync-save-interval");
    let saved = || CollectorConfig::load(&pc.config()).unwrap();
    assert_eq!(saved().server_sync_interval_minutes, Some(60));

    fill(&mut cx, "sync-minutes", "0");
    click(&mut cx, "sync-save-interval");
    assert_eq!(saved().server_sync_interval_minutes, Some(600));
    fill(&mut cx, "sync-minutes", "0");
    click(&mut cx, "sync-save-interval");
    assert_eq!(saved().server_sync_interval_minutes, Some(600));

    click(&mut cx, "sync-with-collection");
    assert!(cx.debug_bounds("sync-minutes").is_none());
    click(&mut cx, "sync-save-interval");
    assert_eq!(saved(), CollectorConfig::default());
}

#[gpui::test]
fn mock_data_turns_the_tab_off(cx: &mut TestAppContext) {
    let data = Arc::new(MockData::new(7, data::now()));
    let (sync, mut cx) = open(data, None, cx);
    assert!(cx.debug_bounds("sync-unavailable").is_some());
    click(&mut cx, "sync-every");
    assert!(cx.debug_bounds("sync-minutes").is_none());
    click(&mut cx, "sync-connect");
    assert!(errors(&sync, &mut cx).is_empty());
    sync.update(&mut cx, |s, cx| {
        s.connect(
            "x".into(),
            "me".into(),
            PASSWORD.into(),
            "pc".into(),
            None,
            cx,
        );
        assert_eq!(s.activity(), None);
        s.sync_now(true, cx);
        assert_eq!(s.activity(), None);
        s.disconnect(cx);
        assert_eq!(s.activity(), None);
    });
}

#[gpui::test]
fn status_refresh_keeps_focus_and_typed_text(cx: &mut TestAppContext) {
    let (server, pc) = (Server::start(), Pc::new());
    let (_, mut cx) = pc.open(cx);
    fill(&mut cx, "sync-username", "me");
    fill(&mut cx, "sync-password", PASSWORD);
    fill(&mut cx, "sync-url", &server.url[..10]);
    cx.executor().advance_clock(CHECK_INTERVAL * 2);
    draw(&mut cx);
    cx.simulate_input(&server.url[10..]);
    click(&mut cx, "sync-connect");
    assert!(server.calls("/login")[0].contains(PASSWORD));
}

#[gpui::test]
fn the_interval_is_read_again_while_waiting(cx: &mut TestAppContext) {
    let (server, pc) = (Server::start(), Pc::new());
    pc.connect(&server);
    pc.save(None);
    let (sync, mut cx) = pc.open(cx);
    let wait = |checks: u32| {
        for _ in 0..checks {
            cx.executor().advance_clock(CHECK_INTERVAL);
            cx.run_until_parked();
        }
        server.calls("/changes").len()
    };
    assert_eq!(wait(3), 0);
    std::fs::write(pc.config(), "privacy = 3").unwrap();
    assert_eq!(wait(1), 0);
    pc.save(Some(0));
    assert_eq!(wait(1), 1);
    assert_eq!(wait(3), 1);
    assert!(errors(&sync, &mut cx).is_empty());
}

#[gpui::test]
fn a_privacy_change_restarts_the_running_sync(cx: &mut TestAppContext) {
    let (server, pc) = (Server::start(), Pc::new());
    pc.connect(&server);
    let (sync, mut cx) = pc.open(cx);
    let mut change_during_a_run = |config: &str| {
        sync.update(&mut cx, |s, cx| {
            s.sync_now(false, cx);
            std::fs::write(pc.config(), config).unwrap();
            s.privacy_saved(PrivacyLevel::Off);
        });
        draw(&mut cx);
        (server.calls("/changes").len(), errors(&sync, &mut cx))
    };
    let (calls, skipped) = change_during_a_run("privacy = 3");
    assert_eq!(calls, 0);
    assert!(skipped.iter().any(|e| e.contains("config.toml")));
    std::fs::remove_file(pc.config()).unwrap();
    assert_eq!(change_during_a_run("privacy = \"off\""), (1, vec![]));
}

#[gpui::test]
fn an_unreadable_config_skips_the_run(cx: &mut TestAppContext) {
    let (server, pc) = (Server::start(), Pc::new());
    pc.connect(&server);
    std::fs::write(pc.config(), "privacy = 3").unwrap();
    let (sync, mut cx) = pc.open(cx);
    click(&mut cx, "sync-server-now");
    assert!(errors(&sync, &mut cx)[0].contains("config.toml"));
    assert!(server.calls("/changes").is_empty());
}

#[gpui::test]
fn a_failed_collection_still_syncs(cx: &mut TestAppContext) {
    let (server, pc) = (Server::start(), Pc::new());
    pc.connect(&server);
    let blocker = pc.dir.path().join("not-a-dir");
    std::fs::write(&blocker, "x").unwrap();
    let collector = Collector::new(
        blocker.join("data"),
        Registry::new(Vec::new()),
        CollectorConfig::default(),
    );
    let source = SyncSource::Collector(Arc::new(collector));
    let shared = cx.update(|cx| Shared::new(pc.data(), source, Some(pc.config()), cx));
    cx.run_until_parked();
    assert!(shared.app_state().read_with(cx, |s, _| s.sync_failed()));
    assert_eq!(server.calls("/changes").len(), 1);
    assert!(
        shared
            .server_sync()
            .read_with(cx, |s, _| s.last_sync().is_some())
    );
}
