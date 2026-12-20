//! JSON-RPC adapters for SQL Server server sessions and blocking chains.

use serde_json::Value;

use crate::driver::ops;
use crate::rpc::{conn_params, req_str, respond};

pub async fn list_server_sessions(id: Value, params: &Value) -> Value {
    let conn = match conn_params(params) {
        Ok(conn) => conn,
        Err(error) => return respond::<()>(id, Err(error)),
    };
    respond(id, ops::list_server_sessions(&conn).await)
}

pub async fn list_server_session_waits(id: Value, params: &Value) -> Value {
    let conn = match conn_params(params) {
        Ok(conn) => conn,
        Err(error) => return respond::<()>(id, Err(error)),
    };
    respond(id, ops::list_server_session_waits(&conn).await)
}

pub async fn terminate_server_session(id: Value, params: &Value) -> Value {
    let (conn, session_id) = match (conn_params(params), req_str(params, "session_id")) {
        (Ok(conn), Ok(session_id)) => (conn, session_id),
        (Err(error), _) | (_, Err(error)) => return respond::<()>(id, Err(error)),
    };
    respond(id, ops::terminate_server_session(&conn, session_id).await)
}
