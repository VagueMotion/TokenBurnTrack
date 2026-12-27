use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext};
use jiff::{SignedDuration, Timestamp};
use tbt_app::app_state::{AppState, AppStateEvent};
use tbt_app::collector_bridge::SyncSource;
use tbt_app::data::{self, DataSource, MockData, StoreData};
use tbt_app::pages::Page;
use tbt_app::pages::settings::ops;
use tbt_app::price_updates::{CHECK_INTERVAL, Fetch, PriceUpdates, RETRY_AFTER, STATE_FILE};
use tbt_app::workspace::{Shared, Workspace};
use tbt_collector::{Collector, CollectorConfig, CollectorLock, LockAttempt, Registry};
use tbt_core::{
    EventId, HarnessId, Micros, ModelPrice, PriceId, PriceSource, SessionUpsert, UsageEvent,
};
use tbt_pricing::PriceCatalog;
use tbt_store::{RecomputeFilter, Store};
use tempfile::TempDir;

type Hook = Box<dyn FnMut() + Send>;

struct Pc {
    dir: TempDir,
    fetches: Arc<AtomicUsize>,
    reply: Arc<Mutex<Result<String, String>>>,
    on_fetch: Arc<Mutex<Option<Hook>>>,
    gate: Arc<Mutex<()>>,
}

fn ago(hours: i64) -> Timestamp {
    Timestamp::now() - SignedDuration::from_hours(hours)
}

fn list(models: &[(&str, &str)]) -> String {
    let entries: Vec<String> = models
        .iter()
        .map(|(model, input)| {
            format!(
                r#""{model}": {{"litellm_provider": "openai", "mode": "chat",
                "input_cost_per_token": {input}e-6, "output_cost_per_token": 1e-5}}"#
            )
        })
        .collect();
    format!("{{{}}}", entries.join(","))
}

fn price(model: &str, source: PriceSource, from: Timestamp, input: &str) -> ModelPrice {
    ModelPrice {
        id: None,
        provider: "openai".into(),
        model_pattern: model.into(),
        effective_from: from,
        effective_to: None,
        input_per_mtok: input.parse().unwrap(),
        output_per_mtok: "10".parse().unwrap(),
        cache_write_5m_per_mtok: None,
        cache_write_1h_per_mtok: None,
        cache_read_per_mtok: None,
        long_context: None,
        source,
    }
}

fn add_call(db: &std::path::Path, provider: &str, model: &str, ts: Timestamp) {
    static KEY: AtomicUsize = AtomicUsize::new(0);
    let key = KEY.fetch_add(1, Ordering::Relaxed);
    let mut store = Store::open(db).unwrap();
    let catalog = PriceCatalog::load(store.model_prices().unwrap()).unwrap();
    let harness = HarnessId::CODEX;
    store.register_harness(&harness, "Codex").unwrap();
    let mut tx = store
        .begin_source_tx(&harness, "/logs/a.jsonl".as_ref())
        .unwrap();
    let project = tx.upsert_project(None).unwrap();
    tx.upsert_session(&SessionUpsert::new(harness.clone(), "s"), project)
        .unwrap();
    let event = catalog.apply(UsageEvent {
        harness,
        dedup_key: format!("call-{key}"),
        session_ext_id: "s".into(),
        ts,
        provider: provider.into(),
        model: model.into(),
        input_tokens: 1000,
        output_tokens: 0,
        cache_write_5m_tokens: 0,
        cache_write_1h_tokens: 0,
        cache_read_tokens: 0,
        reasoning_tokens: 0,
        reported_cost: None,
        project_path: None,
        git_branch: None,
        raw: None,
    });
    assert_eq!(tx.insert_events(&[event]).unwrap(), 1);
    tx.commit().unwrap();
}

impl Pc {
    fn new() -> Pc {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("data")).unwrap();
        let pc = Pc {
            dir,
            fetches: Arc::default(),
            reply: Arc::new(Mutex::new(Ok(list(&[])))),
            on_fetch: Arc::default(),
            gate: Arc::default(),
        };
        Store::open(&pc.db()).unwrap();
        pc
    }

    fn data_dir(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn db(&self) -> PathBuf {
        tbt_store::paths::db_path(&self.data_dir())
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("config.toml")
    }

    fn toggles(&self, daily: bool, new_models: bool) {
        CollectorConfig {
            update_prices_daily: daily,
            update_prices_for_new_models: new_models,
            ..CollectorConfig::default()
        }
        .save(&self.config())
        .unwrap();
    }

    fn lists(&self, models: &[(&str, &str)]) {
        *self.reply.lock().unwrap() = Ok(list(models));
    }

    fn during_fetch(&self, hook: impl FnMut() + Send + 'static) {
        *self.on_fetch.lock().unwrap() = Some(Box::new(hook));
    }

    fn fetch(&self) -> Fetch {
        let (fetches, reply, hook) = (
            self.fetches.clone(),
            self.reply.clone(),
            self.on_fetch.clone(),
        );
        Arc::new(move || {
            fetches.fetch_add(1, Ordering::Relaxed);
            if let Some(hook) = hook.lock().unwrap().as_mut() {
                hook();
            }
            reply.lock().unwrap().clone().map_err(anyhow::Error::msg)
        })
    }

    fn start(&self, cx: &mut TestAppContext) -> Entity<PriceUpdates> {
        let state = cx.new(|_| AppState::default());
        self.start_with(state, cx)
    }

    fn start_with(&self, state: Entity<AppState>, cx: &mut TestAppContext) -> Entity<PriceUpdates> {
        let (gate, db, config, fetch) = (
            self.gate.clone(),
            Some(self.db()),
            Some(self.config()),
            self.fetch(),
        );
        cx.new(|cx| PriceUpdates::new(state, gate, db, config, fetch, cx))
    }

    fn fetches(&self) -> usize {
        self.fetches.load(Ordering::Relaxed)
    }

    fn insert(&self, price: ModelPrice) -> PriceId {
        Store::open(&self.db())
            .unwrap()
            .insert_price(&price)
            .unwrap()
    }

    fn call(&self, provider: &str, model: &str, ts: Timestamp) {
        add_call(&self.db(), provider, model, ts);
    }

    fn rows(&self, model: &str) -> Vec<ModelPrice> {
        let mut rows = ops::load_prices(Some(&self.db())).unwrap();
        rows.retain(|p| p.model_pattern == model);
        rows
    }

    fn costs(&self, model: &str) -> Vec<i64> {
        self.calls(model)
            .iter()
            .map(|(_, cost, _)| cost.0)
            .collect()
    }

    fn calls(&self, model: &str) -> Vec<(EventId, Micros, Option<PriceId>)> {
        let filter = RecomputeFilter {
            model: Some(model.into()),
            ..Default::default()
        };
        Store::open_read_only(&self.db())
            .unwrap()
            .events_for_recompute(&filter, None, 100)
            .unwrap()
            .into_iter()
            .map(|r| (r.id, r.cost, r.price_id))
            .collect()
    }

    fn state(&self) -> serde_json::Value {
        let text = std::fs::read_to_string(self.data_dir().join(STATE_FILE)).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn set_state(&self, key: &str, at: Timestamp) {
        let path = self.data_dir().join(STATE_FILE);
        let mut state = match path.exists() {
            true => self.state(),
            false => serde_json::json!({}),
        };
        state[key] = at.to_string().into();
        std::fs::write(path, state.to_string()).unwrap();
    }
}

fn wait(cx: &mut TestAppContext, checks: u32) {
    for _ in 0..checks {
        cx.executor().advance_clock(CHECK_INTERVAL);
        cx.run_until_parked();
    }
}

fn error(updates: &Entity<PriceUpdates>, cx: &TestAppContext) -> Option<String> {
    updates.read_with(cx, |p, _| p.error().map(str::to_owned))
}

#[gpui::test]
fn both_toggles_off_never_fetch(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.call("openai", "gpt-new", ago(1));
    pc.toggles(false, false);
    let updates = pc.start(cx);
    wait(cx, 3);
    updates.update(cx, |p, cx| p.check_now(cx));
    cx.run_until_parked();
    assert_eq!(pc.fetches(), 0);
}

#[gpui::test]
fn without_a_config_only_new_models_are_priced(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.lists(&[("gpt-new", "2"), ("gpt-other", "3")]);
    let _updates = pc.start(cx);
    wait(cx, 3);
    assert_eq!(pc.fetches(), 0);

    pc.call("openai", "gpt-new", ago(1));
    wait(cx, 3);
    assert_eq!(pc.fetches(), 1);
    assert_eq!(pc.costs("gpt-new"), [2000]);
    assert!(pc.rows("gpt-other").is_empty());
}

#[gpui::test]
fn daily_fetches_once_and_again_after_24_hours(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.toggles(true, false);
    pc.lists(&[("gpt-a", "2")]);
    let first = pc.start(cx);
    cx.run_until_parked();
    assert_eq!(pc.fetches(), 0);
    wait(cx, 4);
    assert_eq!(pc.fetches(), 1);
    assert_eq!(pc.rows("gpt-a").len(), 1);
    assert!(pc.state()["last_model_check"].is_null());
    drop(first);

    for (last, fetches) in [(ago(23), 1), (ago(24), 2), (ago(-5), 3)] {
        pc.set_state("last_full_pull", last);
        let _next = pc.start(cx);
        wait(cx, 3);
        assert_eq!(pc.fetches(), fetches);
    }

    std::fs::write(pc.data_dir().join(STATE_FILE), "{nope").unwrap();
    let _next = pc.start(cx);
    wait(cx, 3);
    assert_eq!(pc.fetches(), 4);
}

#[gpui::test]
fn a_new_model_is_priced_and_other_prices_stay(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.insert(price("gpt-old", PriceSource::Imported, ago(100), "1"));
    pc.call("openai", "gpt-old", ago(5));
    pc.lists(&[("gpt-old", "9"), ("gpt-new", "2"), ("gpt-unused", "3")]);
    pc.toggles(false, true);
    let state = cx.new(|_| AppState::default());
    let changes = Arc::new(AtomicUsize::new(0));
    let count = changes.clone();
    let _subscription = cx.update(|cx| {
        cx.subscribe(&state, move |_, event: &AppStateEvent, _| {
            if *event == AppStateEvent::DataChanged {
                count.fetch_add(1, Ordering::Relaxed);
            }
        })
    });
    let _updates = pc.start_with(state, cx);
    wait(cx, 2);
    assert_eq!(pc.fetches(), 0);

    pc.call("openai", "gpt-new", ago(30));
    pc.call("openai", "gpt-new", ago(1));
    wait(cx, 4);
    assert_eq!(pc.fetches(), 1);
    assert_eq!(changes.load(Ordering::Relaxed), 1);
    assert_eq!(pc.costs("gpt-new"), [2000, 2000]);
    assert_eq!(pc.costs("gpt-old"), [1000]);
    let old = pc.rows("gpt-old");
    assert_eq!((old.len(), old[0].effective_to), (1, None));
    assert!(pc.rows("gpt-unused").is_empty());
    assert!(pc.state()["last_full_pull"].is_null());
}

#[gpui::test]
fn a_new_model_between_daily_pulls_imports_only_itself(cx: &mut TestAppContext) {
    let pc = Pc::new();
    let last_full = ago(3);
    pc.set_state("last_full_pull", last_full);
    pc.insert(price("gpt-old", PriceSource::Imported, ago(100), "1"));
    pc.lists(&[("gpt-old", "9"), ("gpt-new", "2")]);
    pc.call("openai", "gpt-new", ago(1));
    pc.toggles(true, true);
    let _updates = pc.start(cx);
    wait(cx, 3);
    assert_eq!(pc.fetches(), 1);
    assert_eq!(pc.costs("gpt-new"), [2000]);
    assert_eq!(pc.rows("gpt-old").len(), 1);
    assert_eq!(pc.state()["last_full_pull"], last_full.to_string());
    assert!(!pc.state()["last_model_check"].is_null());
}

#[gpui::test]
fn both_due_is_one_full_pull_that_backdates(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.lists(&[("gpt-other", "9"), ("gpt-new", "2")]);
    pc.call("openai", "gpt-new", ago(1));
    pc.call("openai", "gpt-unlisted", ago(1));
    pc.toggles(true, true);
    let _updates = pc.start(cx);
    wait(cx, 3);
    assert_eq!(pc.fetches(), 1);
    assert_eq!(pc.costs("gpt-new"), [2000]);
    assert_eq!(pc.rows("gpt-other").len(), 1);
    assert_eq!(
        pc.state()["checked_models"],
        serde_json::json!([["openai", "gpt-unlisted"]])
    );
}

#[gpui::test]
fn local_and_already_matched_models_never_fetch(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.insert(price("gpt-user", PriceSource::User, ago(1), "1"));
    let closed = ModelPrice {
        effective_to: Some(ago(90)),
        ..price("gpt-bundled*", PriceSource::Bundled, ago(100), "1")
    };
    pc.insert(closed.clone());
    pc.insert(ModelPrice {
        model_pattern: "gpt-imported".into(),
        source: PriceSource::Imported,
        ..closed
    });
    pc.insert(price("gpt-glob*", PriceSource::Imported, ago(1), "1"));
    for (provider, model) in [
        ("lmstudio", "qwen"),
        ("ollama", "gpt-new"),
        ("openai", "gpt-user"),
        ("openai", "gpt-bundled-2"),
        ("openai", "gpt-imported"),
        ("openai", "gpt-glob-2"),
    ] {
        pc.call(provider, model, ago(5));
        assert_eq!(pc.calls(model).last().unwrap().2, None, "{model}");
    }
    pc.toggles(false, true);
    let _updates = pc.start(cx);
    wait(cx, 3);
    assert_eq!(pc.fetches(), 0);
}

#[gpui::test]
fn an_unlisted_model_is_checked_daily_while_in_use(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.toggles(false, true);
    pc.call("openai", "gpt-unlisted", ago(31 * 24));
    let first = pc.start(cx);
    wait(cx, 4);
    assert_eq!(pc.fetches(), 1);
    drop(first);

    pc.set_state("last_model_check", ago(25));
    let second = pc.start(cx);
    wait(cx, 4);
    assert_eq!(pc.fetches(), 1);
    pc.call("openai", "gpt-unlisted", ago(29 * 24));
    wait(cx, 4);
    assert_eq!(pc.fetches(), 2);
    drop(second);

    pc.set_state("last_model_check", ago(23));
    let _third = pc.start(cx);
    wait(cx, 4);
    assert_eq!(pc.fetches(), 2);
}

#[gpui::test]
fn a_daily_pull_keeps_past_costs_until_new_models_is_on(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.insert(price("gpt-old", PriceSource::Bundled, ago(100), "1"));
    pc.call("openai", "gpt-old", ago(5));
    pc.call("openai", "gpt-new", ago(5));
    pc.lists(&[("gpt-old", "9"), ("gpt-new", "2")]);
    pc.toggles(true, false);
    let updates = pc.start(cx);
    wait(cx, 2);
    assert_eq!(pc.fetches(), 1);
    assert_eq!(pc.costs("gpt-old"), [1000]);
    assert_eq!(pc.costs("gpt-new"), [0]);
    assert_eq!(pc.rows("gpt-new").len(), 1);

    pc.toggles(true, true);
    updates.update(cx, |p, cx| p.check_now(cx));
    cx.run_until_parked();
    assert_eq!(pc.fetches(), 1);
    assert_eq!(pc.costs("gpt-new"), [2000]);
    assert_eq!(pc.costs("gpt-old"), [1000]);
}

#[gpui::test]
fn a_checked_model_listed_by_a_daily_pull_is_priced_when_switched_on(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.call("openai", "gpt-new", ago(5));
    pc.toggles(false, true);
    let updates = pc.start(cx);
    wait(cx, 2);
    assert_eq!((pc.fetches(), pc.costs("gpt-new")), (1, vec![0]));

    pc.lists(&[("gpt-new", "2")]);
    pc.toggles(true, false);
    updates.update(cx, |p, cx| p.check_now(cx));
    cx.run_until_parked();
    assert_eq!((pc.fetches(), pc.costs("gpt-new")), (2, vec![0]));

    pc.toggles(true, true);
    updates.update(cx, |p, cx| p.check_now(cx));
    cx.run_until_parked();
    assert_eq!((pc.fetches(), pc.costs("gpt-new")), (2, vec![2000]));
}

#[gpui::test]
fn calls_left_unpriced_by_an_interrupted_update_are_priced(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.call("openai", "gpt-new", ago(5));
    pc.call("openai", "gpt-new", ago(3));
    pc.insert(price("gpt-new", PriceSource::Imported, ago(5), "2"));
    assert_eq!(pc.costs("gpt-new"), [0, 0]);
    pc.toggles(false, true);
    let _updates = pc.start(cx);
    wait(cx, 3);
    assert_eq!((pc.fetches(), pc.costs("gpt-new")), (0, vec![2000, 2000]));
}

#[gpui::test]
fn a_call_covered_by_a_bundled_row_does_not_move_the_imported_row(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.call("openai", "gpt-old", ago(40));
    pc.insert(price("gpt-old", PriceSource::Bundled, ago(100), "1"));
    pc.call("openai", "gpt-old", ago(30));
    let imported = price("gpt-old", PriceSource::Imported, ago(10), "9");
    pc.insert(imported.clone());
    assert_eq!(pc.costs("gpt-old"), [0, 1000]);
    pc.toggles(false, true);
    let _updates = pc.start(cx);
    wait(cx, 2);
    assert_eq!((pc.fetches(), pc.costs("gpt-old")), (0, vec![1000, 1000]));
    let rows = pc.rows("gpt-old");
    assert!(
        rows.iter()
            .any(|p| p.source == PriceSource::Imported
                && p.effective_from == imported.effective_from)
    );
}

#[gpui::test]
fn older_calls_of_an_imported_model_need_no_download(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.call("openai", "gpt-new", ago(5));
    pc.lists(&[("gpt-new", "2")]);
    pc.toggles(false, true);
    let _updates = pc.start(cx);
    wait(cx, 1);
    assert_eq!((pc.fetches(), pc.costs("gpt-new")), (1, vec![2000]));

    pc.call("openai", "gpt-new", ago(50));
    wait(cx, 2);
    assert_eq!((pc.fetches(), pc.costs("gpt-new")), (1, vec![2000, 2000]));
}

#[gpui::test]
fn a_failing_model_check_does_not_hide_the_daily_error(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.insert(price("gpt-bad", PriceSource::User, ago(5), "-1"));
    pc.toggles(true, true);
    let updates = pc.start(cx);
    wait(cx, 2);
    assert_eq!(pc.fetches(), 1);
    assert!(error(&updates, cx).unwrap().contains("negative rate"));
}

#[gpui::test]
fn a_failing_model_check_shows_its_error(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.insert(price("gpt-bad", PriceSource::User, ago(5), "-1"));
    pc.toggles(false, true);
    let updates = pc.start(cx);
    wait(cx, 2);
    assert_eq!(pc.fetches(), 0);
    assert!(error(&updates, cx).unwrap().contains("negative rate"));
}

#[gpui::test]
fn a_missing_database_is_not_an_error(cx: &mut TestAppContext) {
    let pc = Pc::new();
    std::fs::remove_file(pc.db()).unwrap();
    pc.toggles(false, true);
    let updates = pc.start(cx);
    wait(cx, 2);
    assert_eq!((pc.fetches(), error(&updates, cx)), (0, None));
    assert!(!pc.db().exists());
}

#[test]
fn replacing_prices_is_all_or_nothing() {
    let pc = Pc::new();
    let old = pc.insert(price("gpt-old", PriceSource::Imported, ago(5), "1"));
    let new = [price("gpt-old", PriceSource::Imported, ago(1), "2")];
    let mut store = Store::open(&pc.db()).unwrap();
    let unknown = PriceId(old.0 + 1000);
    assert!(
        store
            .replace_prices(&[(old, ago(1)), (unknown, ago(1))], &new)
            .is_err()
    );
    let rows = pc.rows("gpt-old");
    assert_eq!((rows.len(), rows[0].effective_to), (1, None));

    store.replace_prices(&[(old, ago(1))], &new).unwrap();
    assert_eq!(pc.rows("gpt-old").len(), 2);
}

#[gpui::test]
fn a_model_that_appears_during_the_download_is_imported(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.toggles(false, true);
    pc.call("openai", "gpt-a", ago(2));
    pc.lists(&[("gpt-a", "2"), ("gpt-b", "3")]);
    let db = pc.db();
    pc.during_fetch(move || add_call(&db, "openai", "gpt-b", ago(1)));
    let _updates = pc.start(cx);
    wait(cx, 3);
    assert_eq!(pc.fetches(), 1);
    assert_eq!(pc.costs("gpt-a"), [2000]);
    assert_eq!(pc.costs("gpt-b"), [3000]);
}

#[gpui::test]
fn a_busy_lock_or_gate_applies_the_same_download_later(cx: &mut TestAppContext) {
    for gate in [false, true] {
        let pc = Pc::new();
        pc.insert(price("gpt-old", PriceSource::Bundled, ago(100), "1"));
        pc.toggles(true, false);
        pc.lists(&[("gpt-old", "9")]);
        let updates = pc.start(cx);
        let held_gate = gate.then(|| pc.gate.lock().unwrap());
        let held_lock = (!gate).then(|| {
            let LockAttempt::Acquired(lock) = CollectorLock::try_acquire(&pc.data_dir()).unwrap()
            else {
                panic!("lock should be free");
            };
            lock
        });
        wait(cx, 3);
        assert_eq!((pc.fetches(), pc.rows("gpt-old").len()), (1, 1));
        assert_eq!(error(&updates, cx), None);
        let ingested = Timestamp::now();
        pc.call("openai", "gpt-old", ingested);

        drop((held_gate, held_lock));
        wait(cx, 1);
        assert_eq!(pc.fetches(), 1);
        let rows = pc.rows("gpt-old");
        assert_eq!(rows.len(), 2);
        assert!(rows[1].effective_from > ingested);
        assert_eq!(pc.costs("gpt-old"), [1000]);
    }
}

#[gpui::test]
fn a_failure_waits_an_hour_or_for_a_click(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.toggles(true, false);
    *pc.reply.lock().unwrap() = Err("no route".into());
    let updates = pc.start(cx);
    let hour = RETRY_AFTER.as_secs().div_ceil(CHECK_INTERVAL.as_secs()) as u32;
    wait(cx, 1);
    assert!(error(&updates, cx).unwrap().contains("no route"));
    wait(cx, hour - 1);
    assert_eq!(pc.fetches(), 1);
    *pc.reply.lock().unwrap() = Ok("<html>".into());
    wait(cx, 1);
    assert_eq!(pc.fetches(), 2);
    assert!(error(&updates, cx).unwrap().contains("LiteLLM price list"));

    wait(cx, 2);
    assert_eq!(pc.fetches(), 2);
    pc.lists(&[("gpt-a", "2")]);
    updates.update(cx, |p, cx| {
        p.check_now(cx);
        assert_eq!(p.error(), None);
        p.check_now(cx);
    });
    cx.run_until_parked();
    assert_eq!(pc.fetches(), 3);
    assert_eq!(error(&updates, cx), None);
    assert_eq!(pc.rows("gpt-a").len(), 1);
}

#[gpui::test]
fn switching_off_during_a_download_drops_it(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.toggles(true, false);
    pc.lists(&[("gpt-a", "2")]);
    let config = pc.config();
    pc.during_fetch(move || {
        CollectorConfig {
            update_prices_for_new_models: false,
            ..CollectorConfig::default()
        }
        .save(&config)
        .unwrap()
    });
    let _updates = pc.start(cx);
    wait(cx, 4);
    assert_eq!(pc.fetches(), 1);
    assert!(pc.rows("gpt-a").is_empty());
    assert!(!pc.data_dir().join(STATE_FILE).exists());
}

#[test]
fn backdating_only_moves_the_earliest_imported_start_earlier() {
    let pc = Pc::new();
    pc.call("openai", "gpt-new", ago(9));
    pc.call("openai", "gpt-kept", ago(1));
    let first = pc.insert(ModelPrice {
        effective_to: Some(ago(4)),
        ..price("gpt-new", PriceSource::Imported, ago(6), "2")
    });
    let second = pc.insert(price("gpt-new", PriceSource::Imported, ago(4), "3"));
    let kept = ModelPrice {
        effective_to: Some(ago(5)),
        ..price("gpt-kept", PriceSource::Imported, ago(8), "2")
    };
    pc.insert(kept.clone());
    pc.call("openai", "gpt-new", ago(5));
    pc.call("openai", "gpt-new", ago(1));
    let before = pc.calls("gpt-new");
    assert_eq!(pc.costs("gpt-new"), [0, 2000, 3000]);

    let out = ops::with_writable_store(&pc.db(), ops::price_from_stored_rows).unwrap();
    assert_eq!((out.rows_written, out.events_changed), (1, 1));
    let after = pc.calls("gpt-new");
    assert_eq!(after[0].2, Some(first));
    assert_eq!(after[1..], before[1..]);
    assert_eq!(after[2].2, Some(second));
    assert_eq!(pc.costs("gpt-new"), [2000, 2000, 3000]);
    assert_eq!(pc.rows("gpt-kept")[0].effective_from, kept.effective_from);
    assert_eq!(pc.costs("gpt-kept"), [0]);

    let again = ops::with_writable_store(&pc.db(), ops::price_from_stored_rows).unwrap();
    assert_eq!(again, ops::Outcome::default());
}

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is drawn"));
    let at = gpui::point(bounds.left() + gpui::px(8.), bounds.center().y);
    cx.simulate_click(at, Modifiers::default());
    draw(cx);
}

fn open_prices(
    pc: &Pc,
    data: Arc<dyn DataSource>,
    cx: &mut TestAppContext,
) -> (Entity<PriceUpdates>, VisualTestContext) {
    cx.update(gpui_component::init);
    let (config, fetch) = (Some(pc.config()), pc.fetch());
    let shared =
        cx.update(|cx| Shared::with_price_fetch(data, SyncSource::Mock, config, fetch, cx));
    let updates = shared.price_updates().clone();
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            let view = cx.new(|cx| Workspace::with_shared(shared, Page::Settings, window, cx));
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        })
        .unwrap()
    });
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    draw(&mut cx);
    click(&mut cx, "settings-tab-Prices");
    (updates, cx)
}

#[gpui::test]
fn each_checkbox_saves_its_key_and_checks_at_once(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.toggles(false, false);
    pc.call("openai", "gpt-new", ago(1));
    let data = Arc::new(StoreData::from_data_dir(Some(pc.data_dir())));
    let (updates, mut cx) = open_prices(&pc, data, cx);
    let saved = || {
        let config = CollectorConfig::load(&pc.config()).unwrap();
        (
            config.update_prices_daily,
            config.update_prices_for_new_models,
        )
    };

    *pc.reply.lock().unwrap() = Err("no route".into());
    click(&mut cx, "auto-prices-new-models");
    assert_eq!((saved(), pc.fetches()), ((false, true), 1));
    assert!(cx.debug_bounds("auto-prices-error").is_some());

    pc.lists(&[("gpt-new", "2")]);
    click(&mut cx, "auto-prices-daily");
    assert_eq!((saved(), pc.fetches()), ((true, true), 2));
    assert!(cx.debug_bounds("auto-prices-error").is_none());
    assert_eq!(pc.costs("gpt-new"), [2000]);

    click(&mut cx, "auto-prices-new-models");
    assert_eq!(saved(), (true, false));

    std::fs::write(pc.config(), "privacy = 3").unwrap();
    click(&mut cx, "auto-prices-daily");
    pc.toggles(true, false);
    click(&mut cx, "auto-prices-daily");
    assert_eq!(saved(), (false, false));
    assert_eq!(pc.fetches(), 2);
    assert!(updates.read_with(&cx, |p, _| p.error().is_none()));
}

#[gpui::test]
fn mock_data_never_fetches(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.toggles(true, true);
    let data = Arc::new(MockData::new(7, data::now()));
    let (updates, mut cx) = open_prices(&pc, data, cx);
    click(&mut cx, "auto-prices-daily");
    assert!(
        CollectorConfig::load(&pc.config())
            .unwrap()
            .update_prices_daily
    );
    updates.update(&mut cx, |p, cx| p.check_now(cx));
    wait(&mut cx, 3);
    assert_eq!(pc.fetches(), 0);
}

#[gpui::test]
fn price_updates_wait_for_the_gate_of_the_collector(cx: &mut TestAppContext) {
    let pc = Pc::new();
    pc.toggles(true, false);
    pc.lists(&[("gpt-new", "2")]);
    let data = Arc::new(StoreData::from_data_dir(Some(pc.data_dir())));
    let (config, fetch) = (Some(pc.config()), pc.fetch());
    let shared =
        cx.update(|cx| Shared::with_price_fetch(data, SyncSource::Mock, config, fetch, cx));
    let gate = shared.collector().read_with(cx, |b, _| b.write_gate());
    let held = gate.lock().unwrap();
    wait(cx, 2);
    assert_eq!((pc.fetches(), pc.rows("gpt-new").len()), (1, 0));
    drop(held);
    wait(cx, 1);
    assert_eq!((pc.fetches(), pc.rows("gpt-new").len()), (1, 1));
}

#[gpui::test]
fn the_collector_waits_for_the_shared_gate(cx: &mut TestAppContext) {
    let pc = Pc::new();
    let collector = Collector::new(
        pc.data_dir(),
        Registry::new(Vec::new()),
        CollectorConfig::default(),
    );
    let source = SyncSource::Collector(Arc::new(collector));
    let state = cx.new(|_| AppState::default());
    let data = Arc::new(StoreData::from_data_dir(Some(pc.data_dir())));
    let config = Some(pc.config());
    let bridge = cx.update(|cx| {
        cx.new(|cx| {
            tbt_app::collector_bridge::CollectorBridge::new(source, state.clone(), data, config, cx)
        })
    });
    let gate = bridge.read_with(cx, |b, _| b.write_gate());
    let released = Arc::new(AtomicBool::new(false));
    let (flag, (held, is_held)) = (released.clone(), std::sync::mpsc::channel());
    let holder = std::thread::spawn(move || {
        let _guard = gate.lock().unwrap();
        held.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        flag.store(true, Ordering::SeqCst);
    });
    is_held.recv().unwrap();
    cx.run_until_parked();
    assert!(released.load(Ordering::SeqCst));
    state.read_with(cx, |s, _| {
        assert!(!s.syncing && !s.daemon_busy && !s.sync_failed());
    });
    holder.join().unwrap();
}
