use serde_json::{json, Value};

use super::*;
use crate::models::BlockingWaitsStatus;
use crate::rpc::handle_line;

#[test]
fn parse_sqlserver_spid_accepts_positive_i16_spids() {
    assert_eq!(parse_sqlserver_spid("51").unwrap(), 51);
    assert_eq!(parse_sqlserver_spid(" 102 ").unwrap(), 102);
    assert_eq!(parse_sqlserver_spid("32767").unwrap(), 32767);
}

#[test]
fn parse_sqlserver_spid_rejects_invalid_and_hostile_inputs() {
    for bad in [
        "",
        "   ",
        "0",
        "-51",
        "32768",
        "999999",
        "51; DROP TABLE users;--",
        "51 WITH STATUSONLY",
        "abc",
        "51.0",
    ] {
        assert!(
            parse_sqlserver_spid(bad).is_err(),
            "expected '{bad}' to be rejected"
        );
    }
}

#[test]
fn build_kill_session_sql_formats_validated_spid() {
    assert_eq!(build_kill_session_sql("57").unwrap(), "KILL 57");
    assert_eq!(build_kill_session_sql(" 88 ").unwrap(), "KILL 88");
    assert!(build_kill_session_sql("57; SELECT 1").is_err());
}

#[test]
fn format_session_state_combines_state_and_wait_type() {
    assert_eq!(
        format_session_state(Some("suspended"), Some("LCK_M_X")).as_deref(),
        Some("suspended (LCK_M_X)")
    );
    assert_eq!(
        format_session_state(Some("running"), None).as_deref(),
        Some("running")
    );
    assert_eq!(
        format_session_state(Some("  "), Some("CXPACKET")).as_deref(),
        Some("CXPACKET")
    );
    assert_eq!(format_session_state(None, Some("   ")), None);
}

#[test]
fn dedupe_wait_edges_removes_duplicates_self_waits_and_blanks() {
    let waits = dedupe_wait_edges(vec![
        ("62".to_string(), "55".to_string()),
        ("62".to_string(), "55".to_string()),
        ("58".to_string(), "55".to_string()),
        ("60".to_string(), "60".to_string()),
        (" ".to_string(), "55".to_string()),
        ("61".to_string(), "".to_string()),
    ]);
    assert_eq!(
        waits,
        vec![
            ServerSessionWait {
                waiting_session_id: "58".to_string(),
                blocking_session_id: "55".to_string(),
            },
            ServerSessionWait {
                waiting_session_id: "62".to_string(),
                blocking_session_id: "55".to_string(),
            },
        ]
    );
}

#[test]
fn permission_error_classification_detects_view_server_state_denials() {
    assert!(is_permission_error_message(
        "SQL Server error 300: VIEW SERVER STATE permission was denied on object 'server', database 'master'. [permission denial; severity 14; state 1]"
    ));
    assert!(is_permission_error_message(
        "SQL Server error 297: The user does not have permission to perform this action. [statement failure; severity 16; state 1]"
    ));
    assert!(is_permission_error_message(
        "SQL Server error 229: The SELECT permission was denied on the object 'dm_exec_requests'. [permission denial; severity 14; state 5]"
    ));
    assert!(!is_permission_error_message("TCP connection reset by peer"));
}

#[test]
fn session_queries_exclude_observer_spid_and_self_waits() {
    assert!(SQLSERVER_SESSIONS_SQL.contains("s.is_user_process = 1"));
    assert!(SQLSERVER_SESSIONS_SQL.contains("s.session_id <> @@SPID"));
    assert!(SQLSERVER_SESSIONS_SQL.contains("NULLIF(r.command, N'') AS command"));
    assert!(SQLSERVER_SESSIONS_SQL.contains("sys.dm_exec_sql_text(r.sql_handle)"));
    assert!(!SQLSERVER_SESSIONS_SQL.contains("most_recent_sql_handle"));
    assert!(!SQLSERVER_SESSIONS_SQL.contains("program_name"));

    assert!(SQLSERVER_WAITS_VISIBILITY_SQL.contains("EngineEdition"));
    assert!(SQLSERVER_WAITS_VISIBILITY_SQL.contains("ProductMajorVersion"));
    assert!(SQLSERVER_WAITS_VISIBILITY_SQL.contains("VIEW SERVER PERFORMANCE STATE"));
    assert!(SQLSERVER_WAITS_VISIBILITY_SQL.contains("VIEW SERVER STATE"));
    assert!(SQLSERVER_WAITS_VISIBILITY_SQL.contains("VIEW DATABASE PERFORMANCE STATE"));
    assert!(SQLSERVER_WAITS_VISIBILITY_SQL.contains("VIEW DATABASE STATE"));

    assert!(SQLSERVER_BLOCKING_WAITS_SQL.contains("r.blocking_session_id > 0"));
    assert!(SQLSERVER_BLOCKING_WAITS_SQL.contains("r.session_id <> @@SPID"));
    assert!(SQLSERVER_BLOCKING_WAITS_SQL.contains("r.blocking_session_id <> @@SPID"));
    assert!(SQLSERVER_BLOCKING_WAITS_SQL.contains("r.session_id <> r.blocking_session_id"));
}

#[test]
fn manifest_declares_server_sessions_and_blocking_chains_capabilities() {
    let manifest: Value =
        serde_json::from_str(include_str!("../../../.tabularium")).expect("valid .tabularium");
    assert_eq!(manifest["capabilities"]["server_sessions"], json!(true));
    assert_eq!(
        manifest["capabilities"]["server_session_cancel"],
        json!(false)
    );
    assert_eq!(
        manifest["capabilities"]["server_session_blocking_chains"],
        json!(true)
    );
}

#[test]
fn waits_result_serializes_with_host_wire_shape() {
    let available = ServerSessionWaitsResult::available(vec![ServerSessionWait {
        waiting_session_id: "62".into(),
        blocking_session_id: "55".into(),
    }]);
    let json_val = serde_json::to_value(&available).unwrap();
    assert_eq!(json_val["status"], "available");
    assert!(json_val.get("message").is_none());
    assert_eq!(json_val["waits"][0]["waiting_session_id"], "62");
    assert_eq!(json_val["waits"][0]["blocking_session_id"], "55");

    let denied = ServerSessionWaitsResult::insufficient_privileges(Some("denied".into()));
    let denied_val = serde_json::to_value(&denied).unwrap();
    assert_eq!(denied_val["status"], "insufficient_privileges");
    assert_eq!(denied_val["message"], "denied");
    assert_eq!(denied.status, BlockingWaitsStatus::InsufficientPrivileges);
}

#[test]
fn terminate_server_session_rpc_rejects_invalid_spid_without_connecting() {
    let request = json!({
        "jsonrpc": "2.0",
        "id": 42,
        "method": "terminate_server_session",
        "params": {
            "params": {
                "driver": "sqlserver",
                "host": "127.0.0.1",
                "port": 1433,
                "username": "sa",
                "database": "master"
            },
            "session_id": "55; DROP TABLE users"
        }
    });

    let response = std::thread::Builder::new()
        .stack_size(crate::WORKER_STACK_SIZE)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(Box::pin(handle_line(&request.to_string())))
        })
        .unwrap()
        .join()
        .unwrap();

    assert_eq!(response["id"], 42);
    assert_eq!(response["error"]["code"], -32000);
    assert!(response["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Invalid SQL Server session ID"));
}
