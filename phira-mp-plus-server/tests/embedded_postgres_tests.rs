//! Integration tests for the managed embedded PostgreSQL subprocess.
//!
//! These tests require PostgreSQL server binaries (`initdb`, `pg_ctl`,
//! `createdb`) on the host. They are skipped when none are found unless
//! `PM_REQUIRE_EMBEDDED_PG` is set, in which case missing binaries fail the
//! test. `PM_EMBEDDED_PG_BIN_DIR` can point at the PostgreSQL `bin` directory.

use phira_mp_plus_server::db::{DbManager, DbPoolConfig};
use phira_mp_plus_server::embedded_postgres::{EmbeddedPostgres, EmbeddedPostgresConfig};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn binary_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    })
}

fn has_server_binaries(dir: &Path) -> bool {
    ["initdb", "pg_ctl", "createdb"]
        .into_iter()
        .all(|name| binary_file(dir, name).is_file())
}

fn find_pg_bin_dir() -> Option<PathBuf> {
    if let Ok(configured) = std::env::var("PM_EMBEDDED_PG_BIN_DIR") {
        let configured = PathBuf::from(configured);
        if has_server_binaries(&configured) {
            return Some(configured);
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            if has_server_binaries(&dir) {
                return Some(dir);
            }
        }
    }
    // Common Debian/Ubuntu and source-install layouts (not on PATH by default).
    for base in [
        "/usr/lib/postgresql",
        "/usr/local/pgsql",
        "/opt/homebrew/opt",
    ] {
        let Ok(entries) = std::fs::read_dir(base) else {
            continue;
        };
        let mut candidates: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path().join("bin"))
            .filter(|dir| has_server_binaries(dir))
            .collect();
        candidates.sort();
        if let Some(dir) = candidates.pop() {
            return Some(dir);
        }
    }
    None
}

fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
    listener.local_addr().expect("local addr").port()
}

#[tokio::test]
async fn embedded_postgres_starts_migrates_reuses_and_stops() {
    let Some(binaries_dir) = find_pg_bin_dir() else {
        if std::env::var("PM_REQUIRE_EMBEDDED_PG").is_ok() {
            panic!(
                "PM_REQUIRE_EMBEDDED_PG is set but no PostgreSQL server binaries \
                 (initdb/pg_ctl/createdb) were found"
            );
        }
        return;
    };

    let root =
        std::env::temp_dir().join(format!("pmp_embedded_pg_{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&root).expect("create embedded PG test root");
    let data_dir = root.join("pgdata");
    let port = free_loopback_port();
    // No explicit `enabled`: the default must be enabled so a config without
    // any external database URL uses embedded PostgreSQL.
    let config = EmbeddedPostgresConfig {
        data_dir: data_dir.to_string_lossy().to_string(),
        port,
        user: "pmp".to_string(),
        database: "pmp".to_string(),
        binaries_dir: Some(binaries_dir.to_string_lossy().to_string()),
        ..Default::default()
    };
    assert!(
        config.enabled,
        "embedded PostgreSQL must be enabled by default"
    );
    assert!(config.validate().is_ok(), "embedded config must validate");
    let expected_url = format!("postgres://pmp@127.0.0.1:{port}/pmp?sslmode=disable");
    assert_eq!(config.database_url(), expected_url);

    let mut cluster = EmbeddedPostgres::start(&config)
        .await
        .expect("start embedded PostgreSQL");
    assert_eq!(cluster.database_url(), expected_url);

    // A second start against a running cluster reuses it (crash-recovery path).
    let mut reused = EmbeddedPostgres::start(&config)
        .await
        .expect("reuse running embedded PostgreSQL");

    // The derived loopback URL connects and runs the normal migrations.
    let db = DbManager::new_with_pool_config(
        &cluster.database_url(),
        DbPoolConfig {
            max_connections: 2,
            ..DbPoolConfig::default()
        },
    )
    .await
    .expect("connect to embedded PostgreSQL and run migrations");
    let schema_version = db.get_schema_version().await;
    assert!(
        schema_version.is_some(),
        "migrations must populate _pmp_schema_version on the embedded cluster"
    );
    let user_count = db.count_users().await;
    assert_eq!(user_count, 0, "fresh embedded cluster starts empty");
    drop(db);

    // `postgres` database is created by initdb; a custom database is created
    // by startup. Verify the configured application database is reachable.
    let custom_port = free_loopback_port();
    let custom_data_dir = root.join("pgdata-custom");
    let custom_config = EmbeddedPostgresConfig {
        data_dir: custom_data_dir.to_string_lossy().to_string(),
        port: custom_port,
        user: "pmp_custom".to_string(),
        database: "pmp_custom_db".to_string(),
        binaries_dir: Some(binaries_dir.to_string_lossy().to_string()),
        ..Default::default()
    };
    let mut custom_cluster = EmbeddedPostgres::start(&custom_config)
        .await
        .expect("start embedded PostgreSQL with custom database");
    let custom_db = DbManager::new_with_pool_config(
        &custom_cluster.database_url(),
        DbPoolConfig {
            max_connections: 1,
            ..DbPoolConfig::default()
        },
    )
    .await
    .expect("connect to custom embedded database");
    assert!(custom_db.get_schema_version().await.is_some());
    drop(custom_db);

    // Stop through the reused handle first; the original stop stays idempotent.
    reused
        .stop()
        .await
        .expect("stop reused embedded PostgreSQL");
    cluster.stop().await.expect("stop embedded PostgreSQL");
    custom_cluster
        .stop()
        .await
        .expect("stop custom embedded PostgreSQL");

    // The cluster must no longer accept connections after stop.
    for stopped_port in [port, custom_port] {
        let result = tokio::time::timeout(
            Duration::from_millis(800),
            tokio::net::TcpStream::connect(("127.0.0.1", stopped_port)),
        )
        .await;
        assert!(
            !matches!(result, Ok(Ok(_))),
            "embedded PostgreSQL on port {stopped_port} still accepts connections after stop"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}
