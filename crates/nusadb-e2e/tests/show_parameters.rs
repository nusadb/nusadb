//! `SHOW` over the wire: `SHOW ALL` lists every parameter, a parameter a client sets reads back,
//! and only a name the server does not have is refused.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use wire_session::{ROOT, ok, one, open, refused, run_as};

#[tokio::test]
async fn show_all_and_client_parameters_over_both_protocols() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut c = open(&engine, ROOT).await;
    ok(&mut c, "SET application_name = 'billing'").await;
    ok(&mut c, "SET myapp.tenant = '7'").await;
    ok(&mut c, "SET TIME ZONE '+07'").await;
    for extended in [false, true] {
        let all = run_as(&mut c, "SHOW ALL", extended).await.unwrap();
        let get = |name: &str| {
            all.iter()
                .find(|r| r[0].as_deref() == Some(name))
                .and_then(|r| r[1].clone())
                .unwrap_or_else(|| panic!("{name} missing from {all:?}"))
        };
        assert_eq!(get("application_name"), "billing");
        assert_eq!(get("myapp.tenant"), "7");
        assert_eq!(get("TimeZone"), "<+07>-07");
        assert_eq!(get("server_version_num"), "100");
        assert_eq!(get("search_path"), "\"$user\", public");
        assert!(all.iter().all(|r| r.len() == 3), "{all:?}");
    }
    assert_eq!(one(&mut c, "SHOW application_name").await, "billing");
    assert_eq!(
        one(&mut c, "SELECT current_setting('application_name')").await,
        "billing"
    );
    assert_eq!(
        one(&mut c, "SHOW TRANSACTION ISOLATION LEVEL").await,
        "read committed"
    );
    assert_eq!(one(&mut c, "SHOW TIME ZONE").await, "<+07>-07");
    assert_eq!(one(&mut c, "SHOW hnsw_ef_search").await, "64");
    ok(&mut c, "RESET application_name").await;
    assert_eq!(one(&mut c, "SHOW application_name").await, "");
    refused(&mut c, "SET server_version_num = 1", "55P02").await;
    refused(&mut c, "SHOW lock_timeouts", "42704").await;
    refused(&mut c, "SHOW myapp.unset", "42704").await;
}
