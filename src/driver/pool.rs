//! mssql-tds connection pool primitives.
//!
//! Pool native TDS clients to support explicit NTLM credentials alongside
//! SQL logins and platform integrated authentication.
//!
//! TLS uses Tabularis' shared `ssl_mode`. The `disable` mode prefers plaintext,
//! `verify-full` requires the system trust store and hostname verification,
//! `require` encrypts while accepting the server certificate, and `prefer`
//! requests encrypted local-development-compatible connections.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use crate::connection::{custom_ca_error, resolve_connection_params};
use crate::driver::error::{bridge_error_requires_discard, format_bridge_error};
use crate::driver::ntlm::NtlmProvider;
use crate::models::ConnectionParams;
use crate::settings::PluginSettings;
use deadpool::managed::{Manager, Metrics, RecycleError, RecycleResult};
use mssql_rs::{
    query::build_params, row::RowSchema, AuthMethod, Config, EncryptionLevel, Error, Row,
    TdsClient, ToSql,
};
use mssql_tds::connection::{
    client_context::ClientContext,
    tds_client::{ResultSet, StatementResult},
};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use tokio::time::timeout;

/// The high-level driver cannot pass a custom SSPI provider to Client::connect.
/// Keep its configuration mapping, then install the provider on the TDS context.
#[derive(Clone)]
pub struct ConnectionConfig {
    datasource: String,
    context: ClientContext,
}

impl std::fmt::Debug for ConnectionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionConfig")
            .field("datasource", &self.datasource)
            .finish_non_exhaustive()
    }
}

pub struct BufferedResults(Vec<Vec<Row>>);

impl BufferedResults {
    pub fn into_results(self) -> Vec<Vec<Row>> {
        self.0
    }

    pub fn into_first_result(self) -> Vec<Row> {
        self.0.into_iter().next().unwrap_or_default()
    }
}

/// Collect internal queries, including empty sets and trailing DML counts.
/// Editor queries have a separate, bounded collector that keeps column headers.
async fn buffered_query(
    client: &mut TdsClient,
    sql: String,
    params: &[&dyn ToSql],
) -> Result<BufferedResults, Error> {
    client.close_query().await?;
    let mut statement = if params.is_empty() {
        client.execute(sql, ()).await?
    } else {
        client
            .execute_sp_executesql(sql, build_params(params)?, ())
            .await?
    };
    let mut sets = Vec::new();
    loop {
        match statement {
            StatementResult::Rows => {
                let schema = RowSchema::from_metadata(client.get_metadata());
                let mut rows = Vec::new();
                while let Some(values) = client.next_row().await? {
                    rows.push(Row::from_schema(schema.clone(), values));
                }
                sets.push(rows);
            }
            StatementResult::NoRows { .. } => {}
            StatementResult::End => return Ok(BufferedResults(sets)),
        }
        statement = client.advance().await?;
    }
}

/// A live TDS client with the query timeout snapshotted by its pool.
pub struct BridgeConnection {
    client: TdsClient,
    query_timeout_seconds: Option<u32>,
    ssl_mode: String,
    recyclable: bool,
}

impl BridgeConnection {
    async fn with_query_timeout<T>(
        seconds: Option<u32>,
        operation: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        match seconds {
            Some(seconds) => timeout(Duration::from_secs(u64::from(seconds)), operation)
                .await
                .map_err(|_| {
                    Error::Conversion(format!("Query timed out after {seconds} seconds"))
                })?,
            None => operation.await,
        }
    }

    pub async fn simple_query(
        &mut self,
        sql: impl Into<String>,
    ) -> Result<BufferedResults, String> {
        self.query(sql, &[]).await
    }

    pub async fn query(
        &mut self,
        sql: impl Into<String>,
        params: &[&dyn ToSql],
    ) -> Result<BufferedResults, String> {
        // A dropped future may leave a partially read packet. Only restore
        // eligibility after a completed operation on a clean session.
        let reusable = std::mem::take(&mut self.recyclable);
        let operation = buffered_query(&mut self.client, sql.into(), params);
        let result = Self::with_query_timeout(self.query_timeout_seconds, operation).await;
        self.recyclable = reusable && !self.client.has_active_transaction();
        self.format_result(result)
    }

    pub async fn execute(
        &mut self,
        sql: impl Into<String>,
        params: &[&dyn ToSql],
    ) -> Result<(), String> {
        self.query(sql, params).await.map(drop)
    }

    fn format_result<T>(&mut self, result: Result<T, Error>) -> Result<T, String> {
        result.map_err(|error| {
            if bridge_error_requires_discard(&error) {
                // Dropping the socket lets SQL Server roll back the
                // transaction and release temp/session state without trying
                // to issue reset commands into an errored transaction stream.
                self.recyclable = false;
            }
            format_bridge_error(&error, Some(&self.ssl_mode))
        })
    }

    pub fn inner_mut(&mut self) -> &mut TdsClient {
        &mut self.client
    }

    pub fn query_timeout_seconds(&self) -> Option<u32> {
        self.query_timeout_seconds
    }

    pub fn ssl_mode(&self) -> &str {
        &self.ssl_mode
    }
}

/// Deadpool `Manager` for native TDS connections.
#[derive(Debug, Clone)]
pub struct BridgeManager {
    config: ConnectionConfig,
    startup_script: Option<String>,
    ssl_mode: String,
    connect_timeout: Duration,
    query_timeout_seconds: Option<u32>,
}

impl BridgeManager {
    pub fn new(
        config: ConnectionConfig,
        startup_script: Option<String>,
        ssl_mode: &str,
        settings: &PluginSettings,
    ) -> Self {
        Self {
            config,
            startup_script,
            ssl_mode: ssl_mode.to_owned(),
            connect_timeout: Duration::from_secs(u64::from(settings.connect_timeout_seconds)),
            query_timeout_seconds: settings
                .query_timeout()
                .map(|_| settings.query_timeout_seconds),
        }
    }

    async fn apply_startup_script(&self, conn: &mut BridgeConnection) -> Result<(), Error> {
        if let Some(script) = self.startup_script.as_deref() {
            let operation = buffered_query(&mut conn.client, script.to_owned(), &[]);
            BridgeConnection::with_query_timeout(conn.query_timeout_seconds, operation).await?;
        }
        Ok(())
    }
}

impl Manager for BridgeManager {
    type Type = BridgeConnection;

    type Error = Error;

    async fn create(&self) -> Result<Self::Type, Self::Error> {
        let provider = TdsConnectionProvider {};
        let connect =
            provider.create_client(self.config.context.clone(), &self.config.datasource, None);
        let client = timeout(self.connect_timeout, connect).await.map_err(|_| {
            Error::Conversion(format!(
                "Connection timed out after {} seconds",
                self.connect_timeout.as_secs()
            ))
        })??;
        let mut connection = BridgeConnection {
            client,
            query_timeout_seconds: self.query_timeout_seconds,
            ssl_mode: self.ssl_mode.clone(),
            recyclable: true,
        };
        self.apply_startup_script(&mut connection).await?;
        Ok(connection)
    }

    async fn recycle(&self, conn: &mut Self::Type, _: &Metrics) -> RecycleResult<Self::Error> {
        if !conn.recyclable
            || conn.client.is_connection_dead()
            || conn.client.has_active_transaction()
        {
            return Err(RecycleError::message(
                "connection was discarded after an error, timeout, transport failure, or open transaction",
            ));
        }

        // RESETCONNECTION clears session state but leaves the isolation level.
        // Drain the reset acknowledgement before applying the startup script.
        let client = &mut conn.client;
        client.close_query().await.map_err(Error::from)?;
        client.prepare_reset_connection(false);
        client
            .execute("SET TRANSACTION ISOLATION LEVEL READ COMMITTED".into(), ())
            .await
            .map_err(Error::from)?;
        client.close_query().await.map_err(Error::from)?;
        self.apply_startup_script(conn)
            .await
            .map_err(RecycleError::Backend)?;
        Ok(())
    }
}

/// Build the TDS connection context from Tabularis `ConnectionParams`.
///
/// Explicit NTLM credentials use integrated authentication with a custom
/// [`NtlmProvider`]. Platform integrated authentication uses the default provider.
pub fn build_config(
    params: &ConnectionParams,
    settings: &PluginSettings,
) -> Result<ConnectionConfig, String> {
    let params = resolve_connection_params(params)?;
    let mut cfg = Config::new();
    cfg.host(params.host.as_deref().unwrap_or("localhost"));
    cfg.port(params.port.unwrap_or(1433));
    cfg.database(params.database.primary());
    if params.integrated_auth || params.ntlm {
        cfg.authentication(AuthMethod::Integrated);
    } else {
        cfg.authentication(AuthMethod::sql_server(
            params.username.as_deref().unwrap_or("sa"),
            params.password.as_deref().unwrap_or(""),
        ));
    }
    cfg.application_name(&settings.application_name);

    if params
        .ssl_ca
        .as_deref()
        .is_some_and(|path| !path.is_empty())
    {
        return Err(custom_ca_error().into());
    }
    if params
        .ssl_cert
        .as_deref()
        .is_some_and(|path| !path.is_empty())
        || params
            .ssl_key
            .as_deref()
            .is_some_and(|path| !path.is_empty())
    {
        return Err("SQL Server client certificates are not supported".into());
    }

    match params.ssl_mode.as_deref() {
        Some("disable" | "disabled") => {
            cfg.encryption(EncryptionLevel::NotSupported);
        }
        Some("require" | "required") => {
            cfg.encryption(EncryptionLevel::Required);
            cfg.trust_cert();
        }
        Some("verify-full" | "verify_identity") => {
            cfg.encryption(EncryptionLevel::Required);
        }
        Some("verify-ca" | "verify_ca") => {
            return Err(
                "SQL Server verify-ca is not supported; use verify-full/verify_identity for certificate and hostname verification"
                    .into(),
            );
        }
        _ => {
            cfg.encryption(EncryptionLevel::On);
            cfg.trust_cert();
        }
    }

    // Explicitly permit self-signed certificates even with a verifying TLS
    // mode. `require` and `prefer` already trust certificates by definition.
    if settings.trust_server_certificate {
        cfg.trust_cert();
    }

    let mut context = cfg.to_client_context();
    if params.ntlm && !params.integrated_auth {
        context.security_context_provider = Some(Arc::new(NtlmProvider::new(
            params.username.as_deref().unwrap_or(""),
            params.password.as_deref().unwrap_or(""),
        )?));
    }
    Ok(ConnectionConfig {
        datasource: cfg.datasource_string(),
        context,
    })
}

#[cfg(test)]
mod tests;
