use internet_uptime_monitor::{
    connections::*,
    model::{Config, now},
    storage::Store,
};

fn endpoint(pid: u32, created: Option<u64>) -> Endpoint {
    Endpoint {
        process: Process {
            pid,
            created_ticks: created,
            name: Some("fixture.exe".into()),
            path: Some("C:/Fixtures/fixture.exe".into()),
        },
        protocol: Protocol::Tcp,
        local: "127.0.0.1:50000".parse().unwrap(),
        remote: Some("192.0.2.1:443".parse().unwrap()),
        state: "Established".into(),
    }
}
fn snapshot(at: f64, endpoints: Vec<Endpoint>) -> Snapshot {
    Snapshot {
        observed_at: at,
        duration_ms: 4,
        endpoints,
        complete: true,
        warnings: Vec::new(),
    }
}
#[test]
fn pid_reuse_and_unknown_lifetimes_never_merge_unrelated_apps() {
    let mut store = Store::memory().unwrap();
    let prefs = Preferences::default();
    for (time, created) in [
        (100.0, Some(10)),
        (110.0, Some(10)),
        (120.0, Some(20)),
        (130.0, None),
        (140.0, None),
    ] {
        store
            .record_connections(&snapshot(time, vec![endpoint(42, created)]), &prefs)
            .unwrap();
    }
    let history = store
        .connections(&ConnectionQuery::range(0.0, 200.0))
        .unwrap();
    assert_eq!(history.rows.len(), 4);
    let old = history
        .rows
        .iter()
        .find(|r| r.process.created_ticks == Some(10))
        .unwrap();
    assert_eq!(old.observations, 2);
    assert_eq!((old.first_seen, old.last_seen), (100.0, 110.0));
    for unknown in history
        .rows
        .iter()
        .filter(|r| r.process.created_ticks.is_none())
    {
        assert!(unknown.process.name.is_none());
        assert!(unknown.process.path.is_none());
        assert_eq!(unknown.observations, 1);
    }
}
#[test]
fn incident_alignment_counts_actual_samples_and_preserves_unknown_udp_peers() {
    let mut store = Store::memory().unwrap();
    let prefs = Preferences::default();
    for at in [105.0, 110.0, 115.0, 120.0] {
        store
            .record_connections(&snapshot(at, vec![endpoint(7, Some(1))]), &prefs)
            .unwrap();
    }
    let mut udp = endpoint(8, Some(2));
    udp.protocol = Protocol::Udp;
    udp.remote = None;
    udp.state = "Bound".into();
    store
        .record_connections(&snapshot(111.0, vec![udp]), &prefs)
        .unwrap();
    let mut query = ConnectionQuery::range(100.0, 130.0);
    query.incident = Some((110.0, 115.0));
    let history = store.connections(&query).unwrap();
    let tcp = history.rows.iter().find(|r| r.protocol == "TCP").unwrap();
    assert_eq!(tcp.observations, 4);
    assert_eq!(tcp.during_incident, 2);
    let udp = history.rows.iter().find(|r| r.protocol == "UDP").unwrap();
    assert!(udp.remote.is_none());
    assert_eq!(udp.state, "Bound");
    assert_eq!(udp.during_incident, 1);
    query.start = 112.0;
    query.end = 114.0;
    assert!(
        store.connections(&query).unwrap().rows.is_empty(),
        "a grouped time span cannot invent an observation between samples"
    );
}
#[test]
fn age_and_count_limits_delete_whole_scans_and_clear_preserves_health_and_settings() {
    let mut store = Store::memory().unwrap();
    let prefs = Preferences {
        retention_days: 1,
        max_observations: 5000,
        ..Default::default()
    };
    let rows: Vec<_> = (0..4096).map(|pid| endpoint(pid, Some(1))).collect();
    store
        .record_connections(&snapshot(100.0, rows.clone()), &prefs)
        .unwrap();
    store
        .record_connections(&snapshot(110.0, rows), &prefs)
        .unwrap();
    let history = store
        .connections(&ConnectionQuery::range(0.0, 200.0))
        .unwrap();
    assert_eq!(history.retained_observations, 4096);
    assert_eq!(history.scan_count, 1);
    assert!(history.truncated);
    store.prune_connections(100_000.0, &prefs).unwrap();
    assert_eq!(
        store
            .connections(&ConnectionQuery::range(0.0, 100_000.0))
            .unwrap()
            .retained_observations,
        0
    );
    let config = Config {
        interval_seconds: 17,
        ..Default::default()
    };
    store.save_config(&config).unwrap();
    store
        .record_connections(&snapshot(100_001.0, vec![endpoint(5, Some(7))]), &prefs)
        .unwrap();
    use internet_uptime_monitor::model::{Probe, Sample, State};
    for (at, state) in [(100_000.0, State::Local), (100_010.0, State::Online)] {
        let probe = Probe {
            name: None,
            address: Some("192.0.2.1".into()),
            ok: Some(state == State::Online),
            latency_ms: None,
            error: None,
        };
        store
            .record(
                &Sample {
                    checked_at: at,
                    state,
                    router: probe.clone(),
                    targets: vec![probe],
                },
                30.0,
            )
            .unwrap();
    }
    store.clear_connections().unwrap();
    assert_eq!(store.config().unwrap(), config);
    assert_eq!(store.report(0.0, 100_020.0, 5, 500).unwrap().check_count, 2);
    assert_eq!(
        store.report(0.0, 100_020.0, 5, 500).unwrap().outage_count,
        1
    );
    assert_eq!(
        store
            .connections(&ConnectionQuery::range(0.0, 200_000.0))
            .unwrap()
            .scan_count,
        0
    );
}
#[test]
fn filters_are_literal_bounded_and_keep_state_changes() {
    let mut store = Store::memory().unwrap();
    let prefs = Preferences::default();
    let first = endpoint(42, Some(1));
    let mut second = first.clone();
    second.state = "Close wait".into();
    store
        .record_connections(&snapshot(10.0, vec![first]), &prefs)
        .unwrap();
    store
        .record_connections(&snapshot(20.0, vec![second]), &prefs)
        .unwrap();
    let mut q = ConnectionQuery::range(0.0, 30.0);
    q.search = "192.0.2.1:443".into();
    q.state = Some("Close wait".into());
    assert_eq!(store.connections(&q).unwrap().rows.len(), 1);
    q.search = "%' OR 1=1 --".into();
    assert!(store.connections(&q).unwrap().rows.is_empty());
    q.search.clear();
    q.state = None;
    q.limit = 1;
    assert!(store.connections(&q).unwrap().truncated);
    q.protocol = Some(Protocol::Udp);
    assert!(store.connections(&q).unwrap().rows.is_empty());
}
#[test]
fn partial_and_unavailable_scans_remain_visible_without_fake_connections() {
    let mut store = Store::memory().unwrap();
    let sample = Snapshot {
        complete: false,
        warnings: vec!["fixture access denied".into()],
        ..snapshot(10.0, Vec::new())
    };
    store
        .record_connections(&sample, &Preferences::default())
        .unwrap();
    let history = store
        .connections(&ConnectionQuery::range(0.0, 20.0))
        .unwrap();
    assert_eq!(history.scan_count, 1);
    assert!(history.rows.is_empty());
    assert!(!history.scans[0].complete);
    assert_eq!(history.scans[0].diagnostic, "fixture access denied");
}
#[test]
fn migrates_v1_in_place_without_resetting_preferences_or_outages() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.sqlite3");
    let at = now();
    {
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE settings(id INTEGER PRIMARY KEY,value TEXT NOT NULL);CREATE TABLE outages(id TEXT PRIMARY KEY,started_at REAL,ended_at REAL,last_seen_at REAL,cause TEXT,status TEXT);PRAGMA user_version=1;").unwrap();
        db.execute("INSERT INTO settings VALUES(1,?)",[r#"{"language":"russian","theme":"dark","interval_seconds":17,"check_updates_automatically":false}"#]).unwrap();
        db.execute(
            "INSERT INTO outages VALUES('old',?,NULL,?,'local','ongoing')",
            [at - 20.0, at - 10.0],
        )
        .unwrap();
    }
    let mut store = Store::open(&path).unwrap();
    let config = store.config().unwrap();
    assert_eq!(config.interval_seconds, 17);
    assert!(!config.check_updates_automatically);
    assert!(!config.connections.enabled);
    assert_eq!(
        config.language,
        internet_uptime_monitor::i18n::Language::Russian
    );
    assert_eq!(config.theme, internet_uptime_monitor::i18n::Theme::Dark);
    let report = store.report(at - 100.0, at, 5, 100).unwrap();
    assert_eq!(report.outages.len(), 1);
    assert_eq!(report.outages[0].status, "interrupted");
    store
        .record_connections(
            &snapshot(at, vec![endpoint(3, Some(1))]),
            &Preferences::default(),
        )
        .unwrap();
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(
        store
            .connections(&ConnectionQuery::range(at - 1.0, at + 1.0))
            .unwrap()
            .rows
            .len(),
        1
    );
    drop(store);
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
            .unwrap(),
        2
    );
}
#[test]
fn refuses_future_database_without_downgrading_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("future.sqlite3");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA user_version=99").unwrap();
    drop(db);
    assert!(Store::open(&path).is_err());
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
            .unwrap(),
        99
    );
}
