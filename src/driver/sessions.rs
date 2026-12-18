//! SQL Server session inspection, termination, and blocking-chain wait reporting
//! (`list_server_sessions`, `list_server_session_waits`, and
//! `terminate_server_session`).

use std::collections::BTreeSet;

use crate::driver::pool::BridgeConnection;
use crate::models::{ServerSession, ServerSessionWait, ServerSessionWaitsResult};

/// Active user sessions from `sys.dm_exec_sessions`, joined with their active
/// request, primary connection (deduplicated for MARS), and active request SQL
/// text. Uses only the current request's `command` and `sql_handle` so sleeping
/// connections report `NULL` for both while remaining visible in the unfiltered
/// list (e.g. as idle blockers). Excludes system processes (`is_user_process = 0`)
/// and the plugin's own observer session (`@@SPID`).
pub(crate) const SQLSERVER_SESSIONS_SQL: &str = r#"
SELECT
    CAST(s.session_id AS NVARCHAR(20)) AS id,
    COALESCE(NULLIF(s.login_name, N''), N'') AS user_name,
    CASE
        WHEN c.client_net_address IS NOT NULL AND c.client_tcp_port IS NOT NULL
            THEN CONCAT(c.client_net_address, N':', CAST(c.client_tcp_port AS NVARCHAR(10)))
        WHEN c.client_net_address IS NOT NULL
            THEN c.client_net_address
        WHEN NULLIF(s.host_name, N'') IS NOT NULL
            THEN s.host_name
        ELSE NULL
    END AS host,
    DB_NAME(COALESCE(r.database_id, s.database_id)) AS database_name,
    NULLIF(r.command, N'') AS command,
    COALESCE(NULLIF(r.status, N''), NULLIF(s.status, N'')) AS state,
    NULLIF(r.wait_type, N'') AS wait_type,
    CASE
        WHEN r.total_elapsed_time IS NOT NULL AND r.total_elapsed_time >= 0
            THEN CAST(r.total_elapsed_time AS BIGINT)
        ELSE NULL
    END AS duration_ms,
    NULLIF(t.text, N'') AS query
FROM sys.dm_exec_sessions AS s
LEFT JOIN sys.dm_exec_requests AS r
    ON r.session_id = s.session_id
OUTER APPLY (
    SELECT TOP (1)
        conn.client_net_address,
        conn.client_tcp_port
    FROM sys.dm_exec_connections AS conn
    WHERE conn.session_id = s.session_id
    ORDER BY
        CASE WHEN conn.parent_connection_id IS NULL THEN 0 ELSE 1 END ASC,
        conn.connect_time ASC
) AS c
OUTER APPLY sys.dm_exec_sql_text(r.sql_handle) AS t
WHERE s.is_user_process = 1
  AND s.session_id <> @@SPID
ORDER BY
    CASE WHEN r.total_elapsed_time IS NULL THEN 1 ELSE 0 END ASC,
    r.total_elapsed_time DESC,
    s.session_id ASC
"#;

/// Engine- and version-appropriate DMV visibility check for
/// `sys.dm_exec_requests`. Without this permission SQL Server silently filters
/// `sys.dm_exec_requests` to the caller's own session instead of raising an
/// error, which would otherwise look like `available` with zero waits.
pub(crate) const SQLSERVER_WAITS_VISIBILITY_SQL: &str = r#"
SELECT CAST(
    CASE
        WHEN CAST(SERVERPROPERTY('EngineEdition') AS INT) = 5 THEN
            CASE
                WHEN COALESCE(HAS_PERMS_BY_NAME(DB_NAME(), 'DATABASE', 'VIEW DATABASE PERFORMANCE STATE'), 0) = 1
                  OR COALESCE(HAS_PERMS_BY_NAME(DB_NAME(), 'DATABASE', 'VIEW DATABASE STATE'), 0) = 1
                THEN 1
                ELSE 0
            END
        WHEN CAST(CAST(SERVERPROPERTY('ProductMajorVersion') AS NVARCHAR(16)) AS INT) >= 16 THEN
            CASE
                WHEN COALESCE(HAS_PERMS_BY_NAME(NULL, NULL, 'VIEW SERVER PERFORMANCE STATE'), 0) = 1
                  OR COALESCE(HAS_PERMS_BY_NAME(NULL, NULL, 'VIEW SERVER STATE'), 0) = 1
                THEN 1
                ELSE 0
            END
        ELSE
            CASE
                WHEN COALESCE(HAS_PERMS_BY_NAME(NULL, NULL, 'VIEW SERVER STATE'), 0) = 1
                THEN 1
                ELSE 0
            END
    END AS INT
) AS has_visibility
"#;

/// Inter-session blocking wait edges from `sys.dm_exec_requests`.
/// Excludes negative system/latch blocker IDs (`<= 0`), intra-query
/// parallelism self-waits (`session_id = blocking_session_id`), and the
/// plugin's own observer session (`@@SPID`).
pub(crate) const SQLSERVER_BLOCKING_WAITS_SQL: &str = r#"
SELECT DISTINCT
    CAST(r.session_id AS NVARCHAR(20)) AS waiting_session_id,
    CAST(r.blocking_session_id AS NVARCHAR(20)) AS blocking_session_id
FROM sys.dm_exec_requests AS r
WHERE r.blocking_session_id > 0
  AND r.session_id <> @@SPID
  AND r.blocking_session_id <> @@SPID
  AND r.session_id <> r.blocking_session_id
ORDER BY waiting_session_id ASC, blocking_session_id ASC
"#;

/// Strictly validate a SQL Server session ID (SPID): positive ASCII integer
/// fitting in `i16` (`1..=32767`).
pub(crate) fn parse_sqlserver_spid(session_id: &str) -> Result<i16, String> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("Invalid SQL Server session ID: '{session_id}'"));
    }
    let spid = trimmed
        .parse::<i16>()
        .map_err(|_| format!("Invalid SQL Server session ID: '{session_id}'"))?;
    if spid <= 0 {
        return Err(format!("Invalid SQL Server session ID: '{session_id}'"));
    }
    Ok(spid)
}

/// Build the `KILL <spid>` statement from a validated SQL Server SPID.
pub(crate) fn build_kill_session_sql(session_id: &str) -> Result<String, String> {
    let spid = parse_sqlserver_spid(session_id)?;
    Ok(format!("KILL {spid}"))
}

pub(crate) fn non_empty_opt(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn format_session_state(state: Option<&str>, wait_type: Option<&str>) -> Option<String> {
    let base = non_empty_opt(state);
    let wait = non_empty_opt(wait_type);
    match (base, wait) {
        (Some(s), Some(w)) => Some(format!("{s} ({w})")),
        (Some(s), None) => Some(s),
        (None, Some(w)) => Some(w),
        (None, None) => None,
    }
}

pub(crate) fn dedupe_wait_edges<I>(edges: I) -> Vec<ServerSessionWait>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut seen = BTreeSet::new();
    for (waiting, blocking) in edges {
        let waiting = waiting.trim().to_owned();
        let blocking = blocking.trim().to_owned();
        if waiting.is_empty() || blocking.is_empty() || waiting == blocking {
            continue;
        }
        seen.insert((waiting, blocking));
    }
    seen.into_iter()
        .map(
            |(waiting_session_id, blocking_session_id)| ServerSessionWait {
                waiting_session_id,
                blocking_session_id,
            },
        )
        .collect()
}

pub(crate) fn is_permission_error_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("[permission denial")
        || lower.contains("sql server error 297:")
        || lower.contains("sql server error 300:")
        || lower.contains("view server state")
        || lower.contains("view server performance state")
        || lower.contains("view database state")
        || lower.contains("view database performance state")
        || lower.contains("permission was denied")
        || lower.contains("does not have permission")
}

pub async fn list_server_sessions(
    conn: &mut BridgeConnection,
) -> Result<Vec<ServerSession>, String> {
    let rows = conn
        .simple_query(SQLSERVER_SESSIONS_SQL)
        .await?
        .into_first_result();

    let mut sessions = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(id) = non_empty_opt(row.get::<&str, _>(0)) else {
            continue;
        };
        let user = row.get::<&str, _>(1).unwrap_or("").trim().to_owned();
        let host = non_empty_opt(row.get::<&str, _>(2));
        let database = non_empty_opt(row.get::<&str, _>(3));
        let command = non_empty_opt(row.get::<&str, _>(4));
        let state = format_session_state(row.get::<&str, _>(5), row.get::<&str, _>(6));
        let duration_ms = row.get::<i64, _>(7).and_then(|v| u64::try_from(v).ok());
        let query = non_empty_opt(row.get::<&str, _>(8));

        sessions.push(ServerSession {
            id,
            user,
            host,
            database,
            command,
            state,
            duration_ms,
            query,
            is_current: false,
        });
    }

    Ok(sessions)
}

pub async fn list_server_session_waits(conn: &mut BridgeConnection) -> ServerSessionWaitsResult {
    let visibility_rows = match conn.simple_query(SQLSERVER_WAITS_VISIBILITY_SQL).await {
        Ok(result) => result.into_first_result(),
        Err(formatted) => {
            return if is_permission_error_message(&formatted) {
                ServerSessionWaitsResult::insufficient_privileges(Some(formatted))
            } else {
                ServerSessionWaitsResult::unavailable(Some(formatted))
            };
        }
    };

    let has_visibility = visibility_rows
        .first()
        .and_then(|row| row.get::<i32, _>(0))
        .unwrap_or(0)
        == 1;

    if !has_visibility {
        return ServerSessionWaitsResult::insufficient_privileges(Some(
            "Insufficient SQL Server privileges to inspect blocking chains (requires VIEW SERVER PERFORMANCE STATE or VIEW SERVER STATE).".to_string(),
        ));
    }

    let rows = match conn.simple_query(SQLSERVER_BLOCKING_WAITS_SQL).await {
        Ok(result) => result.into_first_result(),
        Err(formatted) => {
            return if is_permission_error_message(&formatted) {
                ServerSessionWaitsResult::insufficient_privileges(Some(formatted))
            } else {
                ServerSessionWaitsResult::unavailable(Some(formatted))
            };
        }
    };

    let edges = rows.into_iter().filter_map(|row| {
        let waiting = row.get::<&str, _>(0)?.to_owned();
        let blocking = row.get::<&str, _>(1)?.to_owned();
        Some((waiting, blocking))
    });

    ServerSessionWaitsResult::available(dedupe_wait_edges(edges))
}

pub async fn terminate_server_session(
    conn: &mut BridgeConnection,
    session_id: &str,
) -> Result<(), String> {
    let sql = build_kill_session_sql(session_id)?;
    conn.simple_query(&sql).await?.into_first_result();
    Ok(())
}

#[cfg(test)]
mod tests;
