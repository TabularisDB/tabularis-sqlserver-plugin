//! Live SQL Server integration coverage for the plugin's JSON-RPC boundary.
//!
//! Every call in this file is sent to the compiled plugin over stdin/stdout,
//! exactly as Tabularis sends it. The suite creates its own database, schema,
//! and scratch tables, so it does not depend on `just seed-sqlserver`.
//!
//! Run against the container started by `just run-sqlserver`:
//!
//! ```bash
//! cargo test --test live_db -- --test-threads=1
//! ```
//!
//! `SQLSERVER_TEST_HOST`, `SQLSERVER_TEST_PORT`, `SQLSERVER_TEST_USER`,
//! `SQLSERVER_TEST_PASSWORD`, `SQLSERVER_TEST_DATABASE`, and
//! `SQLSERVER_PLUGIN_BIN` override the local defaults.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};

use base64::Engine as _;
use serde_json::{json, Value};

const TEST_SCHEMA: &str = "ss003";

#[test]
fn minimal_commit_transaction_batch() {
    let mut plugin = Plugin::with_scratch_database();
    plugin.execute("BEGIN TRANSACTION; COMMIT TRANSACTION;");
    let state = plugin.execute("SELECT @@TRANCOUNT AS transaction_count");
    assert_eq!(state["rows"], json!([[0]]));

    let committed = plugin.execute(
        "CREATE TABLE #ss044_commit (id INT NOT NULL); \
         BEGIN TRANSACTION; \
         INSERT INTO #ss044_commit VALUES (44); \
         COMMIT TRANSACTION; \
         SELECT id, @@TRANCOUNT AS transaction_count FROM #ss044_commit",
    );
    assert_eq!(committed["rows"], json!([[44, 0]]));
}

#[test]
fn unicode_login_and_password_connect() {
    const LOGIN: &str = "ss051_ö_login";
    const PASSWORD: &str = "Ss051!Pässwörd9";

    let mut plugin = Plugin::spawn();
    let admin = connection_params_for("master", "ss051-admin");
    plugin.execute_with(
        &admin,
        format!(
            "IF SUSER_ID(N'{LOGIN}') IS NOT NULL DROP LOGIN [{LOGIN}]; \
             CREATE LOGIN [{LOGIN}] WITH PASSWORD = N'{PASSWORD}', CHECK_POLICY = OFF"
        ),
    );

    for ssl_mode in ["disable", "preferred", "require"] {
        let mut params = connection_params_for("master", &format!("ss051-{ssl_mode}"));
        params["username"] = json!(LOGIN);
        params["password"] = json!(PASSWORD);
        params["ssl_mode"] = json!(ssl_mode);
        plugin.call_ok("test_connection", json!({ "params": params }));
        let result = plugin.execute_with(&params, "SELECT CAST(51 AS INT) AS connected");
        assert_eq!(result["rows"], json!([[51]]), "ssl_mode={ssl_mode}");
    }

    plugin.call_ok("shutdown", json!({}));
    plugin.execute_with(&admin, format!("DROP LOGIN [{LOGIN}]"));
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn test_database() -> String {
    env_or("SQLSERVER_TEST_DATABASE", "tabularis_test")
}

fn connection_params_for(database: &str, connection_id: &str) -> Value {
    json!({
        "driver": "sqlserver",
        "host": env_or("SQLSERVER_TEST_HOST", "127.0.0.1"),
        "port": env_or("SQLSERVER_TEST_PORT", "1433")
            .parse::<u16>()
            .expect("SQLSERVER_TEST_PORT must be a valid port"),
        "username": env_or("SQLSERVER_TEST_USER", "sa"),
        "password": env_or("SQLSERVER_TEST_PASSWORD", "Str0ng!Passw0rd"),
        "database": database,
        "ssl_mode": "require",
        "connection_id": connection_id,
    })
}

fn connection_params() -> Value {
    connection_params_for(&test_database(), "ss003-live")
}

fn bracket_quote(identifier: &str) -> String {
    format!("[{}]", identifier.replace(']', "]]"))
}

fn string_literal(value: &str) -> String {
    value.replace('\'', "''")
}

fn url_encode_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn brace_connection_value(value: &str) -> String {
    format!("{{{}}}", value.replace('}', "}}"))
}

/// A running plugin process driven through real newline-delimited JSON-RPC.
struct Plugin {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl Plugin {
    fn spawn() -> Self {
        let bin = std::env::var("SQLSERVER_PLUGIN_BIN")
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_sqlserver-plugin").to_string());
        let mut child = Command::new(bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("failed to spawn plugin binary");
        let stdin = child.stdin.take().expect("plugin stdin was not piped");
        let stdout = BufReader::new(child.stdout.take().expect("plugin stdout was not piped"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn with_scratch_database() -> Self {
        let mut plugin = Self::spawn();
        let database = test_database();

        if !database.eq_ignore_ascii_case("master") {
            let create_database = format!(
                "IF DB_ID(N'{}') IS NULL EXEC(N'CREATE DATABASE {}')",
                string_literal(&database),
                bracket_quote(&database),
            );
            plugin.call_ok(
                "execute_query",
                json!({
                    "params": connection_params_for("master", "ss003-master"),
                    "query": create_database,
                }),
            );
        }

        plugin.call_ok(
            "execute_query",
            json!({
                "params": connection_params(),
                "query": format!(
                    "IF SCHEMA_ID(N'{TEST_SCHEMA}') IS NULL EXEC(N'CREATE SCHEMA [{TEST_SCHEMA}]')"
                ),
            }),
        );
        plugin
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
            "id": id,
        });
        let mut line = serde_json::to_string(&request).expect("serialize JSON-RPC request");
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .expect("write request to plugin stdin");
        self.stdin.flush().expect("flush plugin stdin");
        id
    }

    fn read_response(&mut self) -> Value {
        let mut response_line = String::new();
        self.stdout
            .read_line(&mut response_line)
            .expect("read response from plugin stdout");
        assert!(
            !response_line.is_empty(),
            "plugin exited without a response"
        );
        serde_json::from_str(response_line.trim()).expect("parse JSON-RPC response")
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        let response = self.read_response();
        assert_eq!(
            response.get("id").and_then(Value::as_u64),
            Some(id),
            "response id must match its request"
        );
        response
    }

    fn call_ok(&mut self, method: &str, params: Value) -> Value {
        let response = self.call(method, params);
        assert!(
            response.get("error").is_none(),
            "{method} returned an error: {:?}",
            response.get("error")
        );
        response
            .get("result")
            .cloned()
            .unwrap_or_else(|| panic!("{method} returned neither result nor error"))
    }

    fn call_error(&mut self, method: &str, params: Value) -> String {
        let response = self.call(method, params);
        response
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{method} unexpectedly succeeded: {response}"))
            .to_string()
    }

    fn execute_with(&mut self, params: &Value, query: impl Into<String>) -> Value {
        self.call_ok(
            "execute_query",
            json!({ "params": params, "query": query.into() }),
        )
    }

    fn execute(&mut self, query: impl Into<String>) -> Value {
        self.execute_with(&connection_params(), query)
    }

    fn reset_table(&mut self, table: &str, definition: &str) {
        self.execute(format!(
            "DROP TABLE IF EXISTS [{TEST_SCHEMA}].[{table}]; \
             CREATE TABLE [{TEST_SCHEMA}].[{table}] ({definition})"
        ));
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn result_rows(result: &Value) -> &Vec<Value> {
    result
        .get("rows")
        .and_then(Value::as_array)
        .expect("query result must contain a rows array")
}

fn blob_wire(bytes: &[u8]) -> Value {
    json!(format!(
        "BLOB:{}:application/octet-stream:{}",
        bytes.len(),
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

fn raw_sql(expression: &str) -> Value {
    json!({ "value": expression, "is_raw": true })
}

#[derive(Clone)]
enum ExpectedCell {
    Exact(Value),
    Approx(f64),
    Blob { exact_size: Option<usize> },
}

struct TypeCase {
    advertised_name: &'static str,
    ddl: &'static str,
    insert: Value,
    inserted: ExpectedCell,
    boundary: Value,
    bounded: ExpectedCell,
    semantic_check: Option<(&'static str, Value)>,
}

impl TypeCase {
    fn exact(
        advertised_name: &'static str,
        ddl: &'static str,
        insert: Value,
        inserted: Value,
        boundary: Value,
        bounded: Value,
    ) -> Self {
        Self {
            advertised_name,
            ddl,
            insert,
            inserted: ExpectedCell::Exact(inserted),
            boundary,
            bounded: ExpectedCell::Exact(bounded),
            semantic_check: None,
        }
    }
}

fn assert_cell(case: &TypeCase, label: &str, actual: &Value, expected: &ExpectedCell) {
    assert_ne!(
        actual,
        &Value::Null,
        "{} {label} silently decoded as null",
        case.advertised_name
    );
    match expected {
        ExpectedCell::Exact(expected) => assert_eq!(
            actual, expected,
            "{} {label} representation",
            case.advertised_name
        ),
        ExpectedCell::Approx(expected) => {
            let actual = actual
                .as_f64()
                .unwrap_or_else(|| panic!("{} {label} must be numeric", case.advertised_name));
            let relative_error = ((actual - expected) / expected).abs();
            assert!(
                relative_error <= f64::from(f32::EPSILON),
                "{} {label}: expected approximately {expected}, got {actual}",
                case.advertised_name
            );
        }
        ExpectedCell::Blob { exact_size } => {
            let wire = actual.as_str().unwrap_or_else(|| {
                panic!("{} {label} must be a BLOB string", case.advertised_name)
            });
            let mut fields = wire.splitn(4, ':');
            assert_eq!(
                fields.next(),
                Some("BLOB"),
                "{} {label}",
                case.advertised_name
            );
            let size = fields
                .next()
                .and_then(|size| size.parse::<usize>().ok())
                .unwrap_or_else(|| {
                    panic!("{} {label} has invalid BLOB size", case.advertised_name)
                });
            assert!(
                size > 0,
                "{} {label} BLOB must not be empty",
                case.advertised_name
            );
            assert_eq!(
                fields.next(),
                Some("application/octet-stream"),
                "{} {label} MIME type",
                case.advertised_name
            );
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(fields.next().expect("BLOB payload"))
                .expect("BLOB base64");
            assert_eq!(
                decoded.len(),
                size,
                "{} {label} byte count",
                case.advertised_name
            );
            if let Some(expected_size) = exact_size {
                assert_eq!(
                    size, *expected_size,
                    "{} {label} size",
                    case.advertised_name
                );
            }
        }
    }
}

fn generated_create_table_sql(
    plugin: &mut Plugin,
    table_name: &str,
    columns: Value,
) -> Vec<String> {
    plugin
        .call_ok(
            "get_create_table_sql",
            json!({ "table_name": table_name, "schema": TEST_SCHEMA, "columns": columns }),
        )
        .as_array()
        .expect("DDL result must be an array")
        .iter()
        .map(|statement| {
            statement
                .as_str()
                .expect("DDL statement must be a string")
                .to_string()
        })
        .collect()
}

#[test]
fn test_connection_and_ping_succeed_with_tls_required() {
    let mut plugin = Plugin::with_scratch_database();
    let test_result = plugin.call_ok("test_connection", json!({ "params": connection_params() }));
    assert_eq!(test_result, json!({ "success": true }));

    let ping_result = plugin.call_ok("ping", json!({ "params": connection_params() }));
    assert_eq!(ping_result, Value::Null);
}

#[test]
fn ddl_creates_identity_composite_and_all_data_type_categories() {
    let mut plugin = Plugin::with_scratch_database();
    for table in ["ddl_identity", "ddl_composite", "ddl_categories"] {
        plugin.execute(format!("DROP TABLE IF EXISTS [{TEST_SCHEMA}].[{table}]"));
    }

    let identity_sql = generated_create_table_sql(
        &mut plugin,
        "ddl_identity",
        json!([
            {
                "name": "id", "data_type": "INT", "is_nullable": false,
                "is_pk": true, "is_auto_increment": true, "default_value": null
            },
            {
                "name": "name", "data_type": "NVARCHAR(100)", "is_nullable": false,
                "is_pk": false, "is_auto_increment": false, "default_value": null
            }
        ]),
    );
    for statement in identity_sql {
        plugin.execute(statement);
    }

    let composite_sql = generated_create_table_sql(
        &mut plugin,
        "ddl_composite",
        json!([
            {
                "name": "tenant_id", "data_type": "INT", "is_nullable": false,
                "is_pk": true, "is_auto_increment": false, "default_value": null
            },
            {
                "name": "record_id", "data_type": "INT", "is_nullable": false,
                "is_pk": true, "is_auto_increment": false, "default_value": null
            },
            {
                "name": "value", "data_type": "NVARCHAR(100)", "is_nullable": true,
                "is_pk": false, "is_auto_increment": false, "default_value": null
            }
        ]),
    );
    for statement in composite_sql {
        plugin.execute(statement);
    }

    // One representative from every manifest category: numeric, text,
    // binary, datetime, boolean, other, and spatial.
    let categories_sql = generated_create_table_sql(
        &mut plugin,
        "ddl_categories",
        json!([
            {
                "name": "numeric_value", "data_type": "DECIMAL(18,2)", "is_nullable": true,
                "is_pk": false, "is_auto_increment": false, "default_value": null
            },
            {
                "name": "text_value", "data_type": "NVARCHAR(100)", "is_nullable": true,
                "is_pk": false, "is_auto_increment": false, "default_value": null
            },
            {
                "name": "binary_value", "data_type": "VARBINARY(100)", "is_nullable": true,
                "is_pk": false, "is_auto_increment": false, "default_value": null
            },
            {
                "name": "datetime_value", "data_type": "DATETIME2", "is_nullable": true,
                "is_pk": false, "is_auto_increment": false, "default_value": null
            },
            {
                "name": "boolean_value", "data_type": "BIT", "is_nullable": true,
                "is_pk": false, "is_auto_increment": false, "default_value": null
            },
            {
                "name": "other_value", "data_type": "UNIQUEIDENTIFIER", "is_nullable": true,
                "is_pk": false, "is_auto_increment": false, "default_value": null
            },
            {
                "name": "spatial_value", "data_type": "GEOGRAPHY", "is_nullable": true,
                "is_pk": false, "is_auto_increment": false, "default_value": null
            }
        ]),
    );
    for statement in categories_sql {
        plugin.execute(statement);
    }

    let identity_columns = plugin.call_ok(
        "get_columns",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA, "table": "ddl_identity"
        }),
    );
    assert_eq!(identity_columns[0]["is_pk"], true);
    assert_eq!(identity_columns[0]["is_auto_increment"], true);

    let composite_columns = plugin.call_ok(
        "get_columns",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA, "table": "ddl_composite"
        }),
    );
    assert_eq!(
        composite_columns
            .as_array()
            .expect("columns array")
            .iter()
            .filter(|column| column["is_pk"] == true)
            .count(),
        2
    );

    let category_columns = plugin.call_ok(
        "get_columns",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA, "table": "ddl_categories"
        }),
    );
    let names: BTreeSet<&str> = category_columns
        .as_array()
        .expect("columns array")
        .iter()
        .filter_map(|column| column["name"].as_str())
        .collect();
    assert_eq!(names.len(), 7);
}

fn advertised_type_cases() -> Vec<TypeCase> {
    vec![
        TypeCase::exact(
            "TINYINT",
            "TINYINT",
            json!(42),
            json!(42),
            json!(255),
            json!(255),
        ),
        TypeCase::exact(
            "SMALLINT",
            "SMALLINT",
            json!(-123),
            json!(-123),
            json!(-32768),
            json!(-32768),
        ),
        TypeCase::exact(
            "INT",
            "INT",
            json!(123456),
            json!(123456),
            json!(2147483647),
            json!(2147483647),
        ),
        TypeCase::exact(
            "BIGINT",
            "BIGINT",
            json!("9007199254740992"),
            json!("9007199254740992"),
            json!("-9223372036854775808"),
            json!("-9223372036854775808"),
        ),
        TypeCase::exact(
            "DECIMAL",
            "DECIMAL(38,10)",
            json!("1234567890123456789012345678.1234567890"),
            json!("1234567890123456789012345678.123456789"),
            json!("-9999999999999999999999999999.9999999999"),
            json!("-9999999999999999999999999999.9999999999"),
        ),
        TypeCase::exact(
            "NUMERIC",
            "NUMERIC(38,0)",
            json!("90071992547409931234567890123456789012"),
            json!("90071992547409931234567890123456789012"),
            json!("99999999999999999999999999999999999999"),
            json!("99999999999999999999999999999999999999"),
        ),
        TypeCase::exact(
            "SMALLMONEY",
            "SMALLMONEY",
            json!("12.3456"),
            json!("12.3456"),
            json!("-214748.3648"),
            json!("-214748.3648"),
        ),
        TypeCase::exact(
            "MONEY",
            "MONEY",
            json!("-12.3400"),
            json!("-12.34"),
            json!("922337203685477.5807"),
            json!("922337203685477.5807"),
        ),
        TypeCase::exact(
            "FLOAT",
            "FLOAT",
            json!(1.25),
            json!(1.25),
            json!(1.7976931348623157e308),
            json!(1.7976931348623157e308),
        ),
        TypeCase {
            advertised_name: "REAL",
            ddl: "REAL",
            insert: json!(1.25),
            inserted: ExpectedCell::Exact(json!(1.25)),
            boundary: json!(3.4028235e38),
            bounded: ExpectedCell::Approx(3.4028235e38),
            semantic_check: None,
        },
        TypeCase::exact(
            "CHAR",
            "CHAR(5)",
            json!("abc"),
            json!("abc  "),
            json!("12345"),
            json!("12345"),
        ),
        TypeCase::exact(
            "VARCHAR",
            "VARCHAR(8)",
            json!("plain"),
            json!("plain"),
            json!("edge'123"),
            json!("edge'123"),
        ),
        TypeCase::exact(
            "VARCHAR(MAX)",
            "VARCHAR(MAX)",
            json!("max text"),
            json!("max text"),
            json!("boundary text"),
            json!("boundary text"),
        ),
        TypeCase::exact(
            "TEXT",
            "TEXT",
            json!("legacy text"),
            json!("legacy text"),
            json!("legacy boundary"),
            json!("legacy boundary"),
        ),
        TypeCase::exact(
            "NCHAR",
            "NCHAR(4)",
            json!("猫"),
            json!("猫   "),
            json!("猫犬鳥魚"),
            json!("猫犬鳥魚"),
        ),
        TypeCase::exact(
            "NVARCHAR",
            "NVARCHAR(16)",
            json!("Grüße 🦀"),
            json!("Grüße 🦀"),
            json!("東京"),
            json!("東京"),
        ),
        TypeCase::exact(
            "NVARCHAR(MAX)",
            "NVARCHAR(MAX)",
            json!("Unicode Ω"),
            json!("Unicode Ω"),
            json!("boundary 🦀"),
            json!("boundary 🦀"),
        ),
        TypeCase::exact(
            "NTEXT",
            "NTEXT",
            json!("legacy Ω"),
            json!("legacy Ω"),
            json!("旧式"),
            json!("旧式"),
        ),
        TypeCase::exact(
            "BINARY",
            "BINARY(4)",
            blob_wire(&[1, 2]),
            blob_wire(&[1, 2, 0, 0]),
            blob_wire(&[0xde, 0xad, 0xbe, 0xef]),
            blob_wire(&[0xde, 0xad, 0xbe, 0xef]),
        ),
        TypeCase::exact(
            "VARBINARY",
            "VARBINARY(8)",
            blob_wire(&[1, 2, 3]),
            blob_wire(&[1, 2, 3]),
            blob_wire(&[0, 1, 2, 3, 4, 5, 6, 7]),
            blob_wire(&[0, 1, 2, 3, 4, 5, 6, 7]),
        ),
        TypeCase::exact(
            "VARBINARY(MAX)",
            "VARBINARY(MAX)",
            blob_wire(&[0xca, 0xfe]),
            blob_wire(&[0xca, 0xfe]),
            blob_wire(&[0xde, 0xad, 0xbe, 0xef]),
            blob_wire(&[0xde, 0xad, 0xbe, 0xef]),
        ),
        TypeCase::exact(
            "IMAGE",
            "IMAGE",
            blob_wire(&[9, 8, 7]),
            blob_wire(&[9, 8, 7]),
            blob_wire(&[6, 5, 4, 3]),
            blob_wire(&[6, 5, 4, 3]),
        ),
        TypeCase::exact(
            "DATE",
            "DATE",
            json!("2024-02-29"),
            json!("2024-02-29"),
            json!("0001-01-01"),
            json!("0001-01-01"),
        ),
        TypeCase::exact(
            "TIME",
            "TIME(7)",
            json!("12:34:56.1234567"),
            json!("12:34:56.1234567"),
            json!("23:59:59.9999999"),
            json!("23:59:59.9999999"),
        ),
        TypeCase::exact(
            "DATETIME",
            "DATETIME",
            json!("2024-01-02 03:04:05.006"),
            json!("2024-01-02 03:04:05.007"),
            json!("9999-12-31 23:59:59.997"),
            json!("9999-12-31 23:59:59.997"),
        ),
        TypeCase::exact(
            "DATETIME2",
            "DATETIME2(7)",
            json!("2024-01-02 03:04:05.1234567"),
            json!("2024-01-02 03:04:05.1234567"),
            json!("9999-12-31 23:59:59.9999999"),
            json!("9999-12-31 23:59:59.9999999"),
        ),
        TypeCase::exact(
            "SMALLDATETIME",
            "SMALLDATETIME",
            json!("2024-01-02 12:34:31"),
            json!("2024-01-02 12:35:00"),
            json!("1900-01-01 00:00:00"),
            json!("1900-01-01 00:00:00"),
        ),
        TypeCase::exact(
            "DATETIMEOFFSET",
            "DATETIMEOFFSET(7)",
            json!("2024-01-02 03:04:05.1234567 +05:30"),
            json!("2024-01-02T03:04:05.123456700+05:30"),
            json!("9999-12-31 23:59:59.9999999 +14:00"),
            json!("9999-12-31T23:59:59.999999900+14:00"),
        ),
        TypeCase::exact(
            "BIT",
            "BIT",
            json!(true),
            json!(true),
            json!(false),
            json!(false),
        ),
        TypeCase::exact(
            "UNIQUEIDENTIFIER",
            "UNIQUEIDENTIFIER",
            json!("00112233-4455-6677-8899-aabbccddeeff"),
            json!("00112233-4455-6677-8899-aabbccddeeff"),
            json!("ffffffff-ffff-ffff-ffff-ffffffffffff"),
            json!("ffffffff-ffff-ffff-ffff-ffffffffffff"),
        ),
        TypeCase::exact(
            "XML",
            "XML",
            json!("<root attr=\"x\">text</root>"),
            json!("<root attr=\"x\">text</root>"),
            json!("<r />"),
            json!("<r/>"),
        ),
        TypeCase::exact(
            "SQL_VARIANT",
            "SQL_VARIANT",
            json!("variant text"),
            json!("variant text"),
            raw_sql("CAST(2147483647 AS INT)"),
            json!(2147483647),
        ),
        TypeCase {
            advertised_name: "HIERARCHYID",
            ddl: "HIERARCHYID",
            insert: raw_sql("hierarchyid::Parse('/1/3/')"),
            inserted: ExpectedCell::Blob { exact_size: None },
            boundary: raw_sql("hierarchyid::Parse('/9/')"),
            bounded: ExpectedCell::Blob { exact_size: None },
            semantic_check: Some(("value.ToString()", json!("/9/"))),
        },
        TypeCase {
            advertised_name: "GEOGRAPHY",
            ddl: "GEOGRAPHY",
            insert: raw_sql("geography::STGeomFromText('POINT (-122.35 47.65)', 4326)"),
            inserted: ExpectedCell::Blob { exact_size: None },
            boundary: raw_sql("geography::STGeomFromText('POINT (180 90)', 4326)"),
            bounded: ExpectedCell::Blob { exact_size: None },
            semantic_check: Some(("value.STSrid", json!(4326))),
        },
        TypeCase {
            advertised_name: "GEOMETRY",
            ddl: "GEOMETRY",
            insert: raw_sql("geometry::STGeomFromText('LINESTRING (0 0, 3 4)', 0)"),
            inserted: ExpectedCell::Blob { exact_size: None },
            boundary: raw_sql("geometry::STGeomFromText('POINT (1 2)', 0)"),
            bounded: ExpectedCell::Blob { exact_size: None },
            semantic_check: Some(("value.ToString()", json!("POINT (1 2)"))),
        },
    ]
}

#[test]
fn advertised_types_round_trip_through_query_insert_update_and_null() {
    let manifest: Value = serde_json::from_str(include_str!("../.tabularium"))
        .expect(".tabularium must be valid JSON");
    let advertised: BTreeSet<String> = manifest["data_types"]
        .as_array()
        .expect("manifest data_types")
        .iter()
        .map(|data_type| data_type["name"].as_str().expect("type name").to_string())
        .collect();
    let cases = advertised_type_cases();
    let covered: BTreeSet<String> = cases
        .iter()
        .map(|case| case.advertised_name.to_string())
        .chain(["ROWVERSION".to_string(), "TIMESTAMP".to_string()])
        .collect();
    assert_eq!(
        covered, advertised,
        "live matrix must cover every advertised type"
    );
    assert!(
        !advertised.contains("JSON") && !advertised.contains("VECTOR"),
        "native JSON and VECTOR require a SQL Server version newer than the 2022 release baseline"
    );

    let mut plugin = Plugin::with_scratch_database();
    for (index, case) in cases.iter().enumerate() {
        let table = format!("type_{index:02}");
        plugin.reset_table(
            &table,
            &format!("id INT PRIMARY KEY, value {} NULL", case.ddl),
        );
        for (id, value) in [
            (1, case.insert.clone()),
            (2, Value::Null),
            (3, case.insert.clone()),
        ] {
            assert_eq!(
                plugin.call_ok(
                    "insert_record",
                    json!({
                        "params": connection_params(), "schema": TEST_SCHEMA, "table": table,
                        "data": { "id": id, "value": value }
                    }),
                ),
                json!(1),
                "{} insert id {id}",
                case.advertised_name
            );
        }
        assert_eq!(
            plugin.call_ok(
                "update_record",
                json!({
                    "params": connection_params(), "schema": TEST_SCHEMA, "table": table,
                    "pk_map": { "id": 3 }, "col_name": "value",
                    "new_val": case.boundary.clone()
                }),
            ),
            json!(1),
            "{} update",
            case.advertised_name
        );

        let result = plugin.execute(format!(
            "SELECT value FROM [{TEST_SCHEMA}].[{table}] ORDER BY id"
        ));
        let rows = result_rows(&result);
        assert_eq!(rows.len(), 3, "{} row count", case.advertised_name);
        assert_cell(case, "representative", &rows[0][0], &case.inserted);
        assert_eq!(
            rows[1][0],
            Value::Null,
            "{} SQL NULL representation",
            case.advertised_name
        );
        assert_cell(case, "boundary", &rows[2][0], &case.bounded);

        if let Some((expression, expected)) = &case.semantic_check {
            let semantic = plugin.execute(format!(
                "SELECT {expression} FROM [{TEST_SCHEMA}].[{table}] WHERE id = 3"
            ));
            assert_eq!(
                semantic["rows"][0][0], *expected,
                "{} raw-expression write semantics",
                case.advertised_name
            );
        }
    }

    // ROWVERSION and its TIMESTAMP synonym are generated concurrency tokens:
    // they have a defined eight-byte read representation but deliberately no
    // NULL, insert-value, or update-value direction.
    for (index, type_name) in ["ROWVERSION", "TIMESTAMP"].iter().enumerate() {
        let table = format!("type_readonly_{index}");
        plugin.reset_table(&table, &format!("id INT PRIMARY KEY, value {type_name}"));
        for id in [1, 2] {
            plugin.call_ok(
                "insert_record",
                json!({
                    "params": connection_params(), "schema": TEST_SCHEMA, "table": table,
                    "data": { "id": id }
                }),
            );
        }
        let result = plugin.execute(format!(
            "SELECT value FROM [{TEST_SCHEMA}].[{table}] ORDER BY id"
        ));
        for row in result_rows(&result) {
            let case = TypeCase {
                advertised_name: type_name,
                ddl: type_name,
                insert: Value::Null,
                inserted: ExpectedCell::Blob {
                    exact_size: Some(8),
                },
                boundary: Value::Null,
                bounded: ExpectedCell::Blob {
                    exact_size: Some(8),
                },
                semantic_check: None,
            };
            assert_cell(&case, "generated value", &row[0], &case.inserted);
        }
        let insert_error = plugin.call_error(
            "insert_record",
            json!({
                "params": connection_params(), "schema": TEST_SCHEMA, "table": table,
                "data": { "id": 3, "value": blob_wire(&[0; 8]) }
            }),
        );
        assert!(
            insert_error.to_ascii_lowercase().contains("timestamp"),
            "{type_name} must reject explicit host inserts: {insert_error}"
        );
        let update_error = plugin.call_error(
            "update_record",
            json!({
                "params": connection_params(), "schema": TEST_SCHEMA, "table": table,
                "pk_map": { "id": 1 }, "col_name": "value",
                "new_val": blob_wire(&[0; 8])
            }),
        );
        assert!(
            update_error.to_ascii_lowercase().contains("timestamp"),
            "{type_name} must reject host updates: {update_error}"
        );
    }
}

#[test]
fn crud_insert_update_and_delete_support_single_and_composite_primary_keys() {
    let mut plugin = Plugin::with_scratch_database();
    plugin.reset_table(
        "crud_single",
        "id INT IDENTITY(1,1) PRIMARY KEY, value NVARCHAR(100) NOT NULL",
    );
    plugin.reset_table(
        "crud_composite",
        "tenant_id INT NOT NULL, record_id INT NOT NULL, value NVARCHAR(100) NOT NULL, \
         PRIMARY KEY (tenant_id, record_id)",
    );

    let inserted = plugin.call_ok(
        "insert_record",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA, "table": "crud_single",
            "data": { "value": "before" }
        }),
    );
    assert_eq!(inserted, json!(1));
    let single_row = plugin.execute(format!(
        "SELECT id, value FROM [{TEST_SCHEMA}].[crud_single]"
    ));
    let single_id = single_row["rows"][0][0].as_i64().expect("identity id");

    assert_eq!(
        plugin.call_ok(
            "update_record",
            json!({
                "params": connection_params(), "schema": TEST_SCHEMA, "table": "crud_single",
                "pk_map": { "id": single_id }, "col_name": "value", "new_val": "after"
            }),
        ),
        json!(1)
    );
    assert_eq!(
        plugin.call_ok(
            "delete_record",
            json!({
                "params": connection_params(), "schema": TEST_SCHEMA, "table": "crud_single",
                "pk_map": { "id": single_id }
            }),
        ),
        json!(1)
    );

    assert_eq!(
        plugin.call_ok(
            "insert_record",
            json!({
                "params": connection_params(), "schema": TEST_SCHEMA,
                "table": "crud_composite",
                "data": { "tenant_id": 7, "record_id": 9, "value": "before" }
            }),
        ),
        json!(1)
    );
    assert_eq!(
        plugin.call_ok(
            "update_record",
            json!({
                "params": connection_params(), "schema": TEST_SCHEMA,
                "table": "crud_composite",
                "pk_map": { "record_id": 9, "tenant_id": 7 },
                "col_name": "value", "new_val": "after"
            }),
        ),
        json!(1)
    );
    let updated = plugin.execute(format!(
        "SELECT value FROM [{TEST_SCHEMA}].[crud_composite] \
         WHERE tenant_id = 7 AND record_id = 9"
    ));
    assert_eq!(updated["rows"][0], json!(["after"]));
    assert_eq!(
        plugin.call_ok(
            "delete_record",
            json!({
                "params": connection_params(), "schema": TEST_SCHEMA,
                "table": "crud_composite", "pk_map": { "tenant_id": 7, "record_id": 9 }
            }),
        ),
        json!(1)
    );
}

#[test]
fn hostile_identifiers_survive_ddl_and_crud_round_trip() {
    const TABLE: &str = "[weird\"name]]";
    const KEY_COLUMN: &str = "order";
    const VALUE_COLUMN: &str = "9Δ\"value]";

    let mut plugin = Plugin::with_scratch_database();
    let table_ref = format!("{}.{}", bracket_quote(TEST_SCHEMA), bracket_quote(TABLE));
    plugin.execute(format!("DROP TABLE IF EXISTS {table_ref}"));

    let create = generated_create_table_sql(
        &mut plugin,
        TABLE,
        json!([
            {
                "name": KEY_COLUMN, "data_type": "INT", "is_nullable": false,
                "is_pk": true, "is_auto_increment": false, "default_value": null
            },
            {
                "name": VALUE_COLUMN, "data_type": "NVARCHAR(100)", "is_nullable": false,
                "is_pk": false, "is_auto_increment": false, "default_value": null
            }
        ]),
    );
    for statement in create {
        plugin.execute(statement);
    }

    assert_eq!(
        plugin.call_ok(
            "insert_record",
            json!({
                "params": connection_params(), "schema": TEST_SCHEMA, "table": TABLE,
                "data": { "order": 7, "9Δ\"value]": "before" }
            }),
        ),
        json!(1)
    );
    assert_eq!(
        plugin.call_ok(
            "update_record",
            json!({
                "params": connection_params(), "schema": TEST_SCHEMA, "table": TABLE,
                "pk_map": { "order": 7 }, "col_name": VALUE_COLUMN, "new_val": "after"
            }),
        ),
        json!(1)
    );

    let selected = plugin.execute(format!(
        "SELECT {} FROM {table_ref} WHERE {} = 7",
        bracket_quote(VALUE_COLUMN),
        bracket_quote(KEY_COLUMN),
    ));
    assert_eq!(selected["columns"], json!([VALUE_COLUMN]));
    assert_eq!(selected["rows"], json!([["after"]]));

    assert_eq!(
        plugin.call_ok(
            "delete_record",
            json!({
                "params": connection_params(), "schema": TEST_SCHEMA, "table": TABLE,
                "pk_map": { "order": 7 }
            }),
        ),
        json!(1)
    );
    plugin.execute(format!("DROP TABLE {table_ref}"));
}

#[test]
fn zero_row_select_preserves_column_headers() {
    let mut plugin = Plugin::with_scratch_database();
    let result = plugin
        .execute("SELECT CAST(1 AS INT) AS id, CAST(N'x' AS NVARCHAR(10)) AS label WHERE 1 = 0");
    assert_eq!(result["columns"], json!(["id", "label"]));
    assert!(result_rows(&result).is_empty());
}

#[test]
fn get_triggers_lists_events_and_timing() {
    let mut plugin = Plugin::with_scratch_database();
    plugin.reset_table("trigger_target", "id INT NOT NULL PRIMARY KEY");
    plugin.execute(format!(
        "EXEC(N'CREATE TRIGGER [{TEST_SCHEMA}].[trg_target_audit] ON [{TEST_SCHEMA}].[trigger_target] \
         AFTER INSERT, UPDATE AS SET NOCOUNT ON')"
    ));

    let triggers = plugin.call_ok(
        "get_triggers",
        json!({ "params": connection_params(), "schema": TEST_SCHEMA }),
    );
    let trigger = triggers
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "trg_target_audit")
        .expect("trigger listed");
    assert_eq!(trigger["table_name"], "trigger_target");
    assert_eq!(trigger["event"], "INSERT OR UPDATE");
    assert_eq!(trigger["timing"], "AFTER");

    plugin.execute(format!("DROP TABLE [{TEST_SCHEMA}].[trigger_target]"));
}

#[test]
fn metadata_introspection_works_at_compatibility_level_100() {
    let mut plugin = Plugin::spawn();
    let master = connection_params_for("master", "ss003-master");
    plugin.execute_with(
        &master,
        "IF DB_ID(N'tabularis_compat100') IS NULL EXEC(N'CREATE DATABASE [tabularis_compat100]'); \
         ALTER DATABASE [tabularis_compat100] SET COMPATIBILITY_LEVEL = 100",
    );
    let params = connection_params_for("tabularis_compat100", "ss003-compat100");
    plugin.execute_with(
        &params,
        "DROP TABLE IF EXISTS dbo.legacy; CREATE TABLE dbo.legacy (id INT NOT NULL PRIMARY KEY)",
    );

    for (method, extra) in [
        ("get_tables", json!({})),
        ("get_columns", json!({ "table": "legacy" })),
        ("get_all_columns_batch", json!({})),
    ] {
        let mut request = json!({ "params": params, "schema": "dbo" });
        request
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        plugin.call_ok(method, request);
    }
}

#[test]
fn multi_statement_and_batch_rpc_preserve_result_sets_and_temp_table_session() {
    let mut plugin = Plugin::with_scratch_database();
    let multi = plugin.execute(
        "SELECT CAST(1 AS INT) AS first_value; \
         CREATE TABLE #ss003_multi (value INT NOT NULL); \
         INSERT INTO #ss003_multi VALUES (2), (3); \
         SELECT value FROM #ss003_multi ORDER BY value",
    );
    assert_eq!(multi["columns"], json!(["first_value"]));
    assert_eq!(multi["rows"], json!([[1]]));
    assert_eq!(multi["additional_results"][0]["columns"], json!(["value"]));
    assert_eq!(multi["additional_results"][0]["rows"], json!([[2], [3]]));

    let batch = plugin.call_ok(
        "execute_query_batch",
        json!({
            "params": connection_params(),
            "queries": [
                "CREATE TABLE #ss003_batch (value INT NOT NULL)",
                "INSERT INTO #ss003_batch VALUES (10), (20)",
                "SELECT value FROM #ss003_batch ORDER BY value"
            ]
        }),
    );
    assert_eq!(batch[1]["result"]["affected_rows"], 2);
    assert_eq!(batch[2]["result"]["columns"], json!(["value"]));
    assert_eq!(batch[2]["result"]["rows"], json!([[10], [20]]));
}

#[test]
fn affected_rows_cover_plain_multi_statement_and_output_dml() {
    let mut plugin = Plugin::with_scratch_database();
    plugin.reset_table("affected_rows", "id INT PRIMARY KEY, value INT NOT NULL");
    plugin.execute(format!(
        "INSERT INTO [{TEST_SCHEMA}].[affected_rows] VALUES (1, 0), (2, 0), (3, 0)"
    ));

    let plain = plugin.execute(format!(
        "UPDATE [{TEST_SCHEMA}].[affected_rows] SET value = 1 WHERE id <= 2"
    ));
    assert_eq!(plain["affected_rows"], 2);
    assert_eq!(plain["rows"], json!([]));

    let multi = plugin.execute(format!(
        "UPDATE [{TEST_SCHEMA}].[affected_rows] SET value = 2; \
         DELETE FROM [{TEST_SCHEMA}].[affected_rows] WHERE id = 3"
    ));
    assert_eq!(
        multi["affected_rows"], 1,
        "a batch reports the final DML statement's @@ROWCOUNT"
    );

    let output = plugin.execute(format!(
        "UPDATE [{TEST_SCHEMA}].[affected_rows] SET value = 3 \
         OUTPUT inserted.id WHERE id <= 2"
    ));
    assert_eq!(output["affected_rows"], 2);
    assert_eq!(output["columns"], json!(["id"]));
    let mut ids: Vec<i64> = result_rows(&output)
        .iter()
        .map(|row| row[0].as_i64().expect("OUTPUT id must be an integer"))
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, [1, 2]);
    assert!(output.get("additional_results").is_none());
}

#[test]
fn identity_insert_succeeds_and_failure_restores_session_state() {
    let mut plugin = Plugin::with_scratch_database();
    plugin.reset_table(
        "identity_first",
        "id INT IDENTITY(1,1) PRIMARY KEY, value NVARCHAR(100) NOT NULL",
    );
    plugin.reset_table(
        "identity_second",
        "id INT IDENTITY(1,1) PRIMARY KEY, value NVARCHAR(100) NOT NULL",
    );

    let explicit = plugin.call_ok(
        "insert_record",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA, "table": "identity_first",
            "data": { "id": 100, "value": "explicit" }
        }),
    );
    assert_eq!(explicit, json!(1));

    let duplicate_error = plugin.call_error(
        "insert_record",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA, "table": "identity_first",
            "data": { "id": 100, "value": "duplicate" }
        }),
    );
    assert!(!duplicate_error.is_empty());

    // SQL Server permits IDENTITY_INSERT ON for only one table per session.
    // An explicit insert into a second table therefore proves the failed
    // first-table batch turned the session-scoped setting back off.
    let recovered = plugin.call_ok(
        "insert_record",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA, "table": "identity_second",
            "data": { "id": 200, "value": "session-recovered" }
        }),
    );
    assert_eq!(recovered, json!(1));
}

#[test]
fn pagination_and_batch_semantics_cover_ordered_unordered_cte_and_dml() {
    let mut plugin = Plugin::with_scratch_database();
    plugin.reset_table(
        "pagination",
        "id INT PRIMARY KEY, touched BIT NOT NULL DEFAULT 0",
    );
    plugin.execute(format!(
        "INSERT INTO [{TEST_SCHEMA}].[pagination] (id) VALUES (1), (2), (3), (4), (5)"
    ));
    let ordered_query = format!("SELECT id FROM [{TEST_SCHEMA}].[pagination] ORDER BY id");

    let page_one = plugin.call_ok(
        "execute_query",
        json!({ "params": connection_params(), "query": ordered_query, "limit": 2, "page": 1 }),
    );
    assert_eq!(page_one["rows"], json!([[1], [2]]));
    assert_eq!(page_one["pagination"]["page"], 1);
    assert_eq!(page_one["pagination"]["page_size"], 2);
    assert_eq!(page_one["pagination"]["has_more"], true);
    assert_eq!(page_one["pagination"]["total_rows"], Value::Null);
    assert_eq!(page_one["truncated"], true);
    assert!(page_one.get("additional_results").is_none());

    let final_page = plugin.call_ok(
        "execute_query",
        json!({ "params": connection_params(), "query": ordered_query, "limit": 2, "page": 3 }),
    );
    assert_eq!(final_page["rows"], json!([[5]]));
    assert_eq!(final_page["pagination"]["has_more"], false);
    assert_eq!(final_page["truncated"], false);

    let unordered = plugin.call_ok(
        "execute_query",
        json!({
            "params": connection_params(),
            "query": format!("SELECT id FROM [{TEST_SCHEMA}].[pagination]"),
            "limit": 2,
            "page": 1
        }),
    );
    assert_eq!(result_rows(&unordered).len(), 2);
    assert_eq!(unordered["pagination"]["has_more"], true);
    assert_eq!(unordered["pagination"]["total_rows"], Value::Null);

    let cte = plugin.call_ok(
        "execute_query",
        json!({
            "params": connection_params(),
            "query": format!(
                "WITH source AS (SELECT id FROM [{TEST_SCHEMA}].[pagination] WHERE id >= 2) \
                 SELECT id FROM source ORDER BY id DESC"
            ),
            "limit": 2,
            "page": 2
        }),
    );
    assert_eq!(cte["rows"], json!([[3], [2]]));
    assert_eq!(cte["pagination"]["has_more"], false);

    let batch = plugin.call_ok(
        "execute_query_batch",
        json!({
            "params": connection_params(),
            "queries": [
                format!("UPDATE [{TEST_SCHEMA}].[pagination] SET touched = 1 WHERE id = 1"),
                ordered_query,
                format!(
                    "SELECT id INTO #ss041_selected FROM [{TEST_SCHEMA}].[pagination] WHERE id <= 3"
                ),
                "SELECT id FROM #ss041_selected ORDER BY id"
            ],
            "limit": 2,
            "page": 1
        }),
    );
    assert_eq!(batch[0]["result"]["affected_rows"], 1);
    assert!(batch[0]["result"].get("additional_results").is_none());
    assert_eq!(batch[1]["result"]["rows"], json!([[1], [2]]));
    assert_eq!(batch[1]["result"]["pagination"]["has_more"], true);
    assert_eq!(batch[2]["result"]["affected_rows"], 3);
    assert_eq!(batch[2]["result"]["rows"], json!([]));
    assert!(batch[2]["result"].get("additional_results").is_none());
    assert_eq!(batch[3]["result"]["rows"], json!([[1], [2]]));
    assert_eq!(batch[3]["result"]["pagination"]["has_more"], true);
}

#[test]
fn explicit_row_limits_bypass_host_pagination_in_single_and_batch_queries() {
    let mut plugin = Plugin::with_scratch_database();
    let source = "(VALUES (1), (2), (3), (4), (5)) AS source(id)";
    let cases = [
        (
            format!("SELECT TOP 3 id FROM {source} ORDER BY id"),
            json!([[1], [2], [3]]),
        ),
        (
            format!("SELECT DISTINCT TOP (3) id FROM {source} ORDER BY id; -- keep limit"),
            json!([[1], [2], [3]]),
        ),
        (
            format!("SELECT TOP (60) PERCENT id FROM {source} ORDER BY id"),
            json!([[1], [2], [3]]),
        ),
        (
            format!("SELECT TOP (3) WITH TIES id FROM {source} ORDER BY id"),
            json!([[1], [2], [3]]),
        ),
        (
            format!("WITH cte AS (SELECT id FROM {source}) SELECT TOP (3) id FROM cte ORDER BY id"),
            json!([[1], [2], [3]]),
        ),
        (
            format!("SELECT id FROM {source} ORDER BY id OFFSET 2 ROWS"),
            json!([[3], [4], [5]]),
        ),
        (
            format!("SELECT id FROM {source} ORDER BY id OFFSET 1 ROWS FETCH NEXT 3 ROWS ONLY"),
            json!([[2], [3], [4]]),
        ),
    ];

    for (query, expected_rows) in &cases {
        let result = plugin.call_ok(
            "execute_query",
            json!({ "params": connection_params(), "query": query, "limit": 1, "page": 2 }),
        );
        assert_eq!(result["rows"], *expected_rows, "{query}");
        assert_eq!(result["pagination"], Value::Null, "{query}");
        assert_eq!(result["truncated"], false, "{query}");
    }

    let queries: Vec<_> = cases.iter().map(|(query, _)| query).collect();
    let batch = plugin.call_ok(
        "execute_query_batch",
        json!({ "params": connection_params(), "queries": queries, "limit": 1, "page": 2 }),
    );
    for (index, (query, expected_rows)) in cases.iter().enumerate() {
        assert_eq!(batch[index]["result"]["rows"], *expected_rows, "{query}");
        assert_eq!(batch[index]["result"]["pagination"], Value::Null, "{query}");
        assert_eq!(batch[index]["result"]["truncated"], false, "{query}");
    }
}

#[test]
fn generated_select_template_executes_without_conflicting_host_pagination() {
    let mut plugin = Plugin::with_scratch_database();
    plugin.reset_table("query_templates", "id INT PRIMARY KEY, label NVARCHAR(30)");
    plugin.execute(format!(
        "INSERT INTO [{TEST_SCHEMA}].[query_templates] VALUES (1, N'one'), (2, N'two'), (3, N'three')"
    ));
    let template = plugin.call_ok(
        "get_table_query_template",
        json!({
            "params": connection_params(),
            "request": { "table": "query_templates", "schema": TEST_SCHEMA,
                         "kind": "select", "columns": ["id", "label"], "limit": 2 }
        }),
    );
    assert!(template.as_str().unwrap().starts_with("SELECT TOP (2)"));
    let result = plugin.call_ok(
        "execute_query",
        json!({ "params": connection_params(), "query": template, "limit": 1, "page": 4 }),
    );
    assert_eq!(result["columns"], json!(["id", "label"]));
    assert_eq!(result_rows(&result).len(), 2);
    assert_eq!(result["pagination"], Value::Null);
    assert_eq!(result["truncated"], false);
}

#[test]
fn generated_templates_escape_identifiers_and_guard_writes() {
    let mut plugin = Plugin::with_scratch_database();
    let table = "query]template_guards";
    let target = format!("[{TEST_SCHEMA}].{}", bracket_quote(table));
    plugin.execute(format!(
        "DROP TABLE IF EXISTS {target}; \
         CREATE TABLE {target} (id INT PRIMARY KEY, [a b] INT, [a-b] INT, [order]]status] NVARCHAR(30)); \
         INSERT INTO {target} VALUES (1, 2, 3, N'open')"
    ));
    let baseline = plugin.execute(format!("SELECT * FROM {target} ORDER BY id"));

    let mut templates = Vec::new();
    for kind in ["select", "update", "delete"] {
        let template = plugin.call_ok(
            "get_table_query_template",
            json!({
                "params": connection_params(),
                "request": { "table": table, "schema": TEST_SCHEMA, "kind": kind,
                             "columns": ["id", "a b", "a-b", "order]status"] }
            }),
        );
        let sql = template.as_str().unwrap().to_string();
        assert!(sql.contains(&target));
        templates.push(sql);
    }
    // Generating previews must not execute them or change the table.
    let after_preview = plugin.execute(format!("SELECT * FROM {target} ORDER BY id"));
    assert_eq!(after_preview["rows"], baseline["rows"]);
    let selected = plugin.execute(&templates[0]);
    assert_eq!(selected["rows"], baseline["rows"]);
    assert_eq!(selected["columns"], baseline["columns"]);

    assert_eq!(templates[1].matches(":value_").count(), 4);
    // Simulate the editor filling its named placeholders with SQL literals.
    let update = templates[1]
        .replace(":value_1", "999")
        .replace(":value_2", "20")
        .replace(":value_3", "30")
        .replace(":value_4", "N'closed'");
    for sql in [update, templates[2].clone()] {
        assert!(sql.ends_with("WHERE 1 = 0;"));
        let result = plugin.execute(sql);
        assert_eq!(result["affected_rows"], 0);
    }
    let after_writes = plugin.execute(format!("SELECT * FROM {target} ORDER BY id"));
    assert_eq!(after_writes["rows"], baseline["rows"]);
}

#[test]
fn million_row_query_is_bounded_and_marks_truncation() {
    let mut plugin = Plugin::with_scratch_database();
    let result = plugin.execute(
        "SELECT TOP (1000000) \
         CAST(ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS INT) AS row_number \
         FROM sys.all_objects AS left_source \
         CROSS JOIN sys.all_objects AS right_source",
    );

    assert_eq!(result_rows(&result).len(), 10_000);
    assert_eq!(result["truncated"], true);
    assert_eq!(result["pagination"], Value::Null);

    // Cancelling the remainder of the TDS stream must leave the pooled
    // connection immediately reusable.
    let recovered = plugin.execute("SELECT CAST(1 AS INT) AS connection_ok");
    assert_eq!(recovered["rows"], json!([[1]]));
}

#[test]
fn request_burst_is_bounded_and_slow_query_does_not_block_ping() {
    let mut plugin = Plugin::with_scratch_database();
    let params = connection_params();
    let started = std::time::Instant::now();
    let slow_id = plugin.send(
        "execute_query",
        json!({
            "params": params,
            "query": "WAITFOR DELAY '00:00:02'; SELECT CAST(1 AS INT) AS finished"
        }),
    );
    let ping_ids: BTreeSet<u64> = (0..200)
        .map(|_| plugin.send("ping", json!({ "params": params })))
        .collect();

    let first = plugin.read_response();
    let first_id = first["id"].as_u64().expect("response id");
    assert!(ping_ids.contains(&first_id), "a ping must finish first");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "the slow query blocked all JSON-RPC workers"
    );

    let mut seen = BTreeSet::from([first_id]);
    for _ in 0..200 {
        let response = plugin.read_response();
        assert!(
            response.get("error").is_none(),
            "burst response: {response}"
        );
        seen.insert(response["id"].as_u64().expect("response id"));
    }
    assert!(seen.contains(&slow_id));
    assert!(ping_ids.iter().all(|id| seen.contains(id)));
}

#[test]
fn syntax_and_constraint_errors_keep_server_details_and_pool_recovery() {
    let mut plugin = Plugin::with_scratch_database();
    plugin.reset_table(
        "errors",
        "id INT PRIMARY KEY, unique_value INT NOT NULL UNIQUE",
    );
    plugin.execute(format!(
        "INSERT INTO [{TEST_SCHEMA}].[errors] VALUES (1, 10)"
    ));

    let syntax_error = plugin.call_error(
        "execute_query",
        json!({
            "params": connection_params(),
            "query": "\nSELECT 1 +"
        }),
    );
    assert!(
        syntax_error.starts_with("SQL Server error 102:"),
        "{syntax_error}"
    );
    assert!(syntax_error.contains("syntax error"), "{syntax_error}");
    assert!(syntax_error.contains("line 2"), "{syntax_error}");
    let after_syntax = plugin.execute("SELECT CAST(1 AS INT) AS connection_ok");
    assert_eq!(after_syntax["rows"], json!([[1]]));

    let constraint_error = plugin.call_error(
        "execute_query",
        json!({
            "params": connection_params(),
            "query": format!(
                "EXEC(N'INSERT INTO [{TEST_SCHEMA}].[errors] VALUES (2, 10)')"
            )
        }),
    );
    assert!(
        constraint_error.starts_with("SQL Server error 2627:"),
        "{constraint_error}"
    );
    assert!(
        constraint_error.contains("constraint violation"),
        "{constraint_error}"
    );
    let after_constraint = plugin.execute(format!(
        "SELECT COUNT(*) AS row_count FROM [{TEST_SCHEMA}].[errors]"
    ));
    assert_eq!(after_constraint["rows"], json!([[1]]));
}

// Issue #37: a runtime error followed by a result set in the same batch used to
// surface as "Expected ColumnMetadata in context" (or hang) instead of the
// server error. insert_record/update_record always hit this shape because they
// append `SELECT @@ROWCOUNT` after the DML.
#[test]
fn runtime_error_followed_by_result_set_returns_server_error() {
    let mut plugin = Plugin::with_scratch_database();
    plugin.reset_table(
        "runtime_errors",
        "id INT PRIMARY KEY, value INT NOT NULL CHECK (value >= 0)",
    );
    plugin.execute(format!(
        "INSERT INTO [{TEST_SCHEMA}].[runtime_errors] VALUES (1, 1)"
    ));

    let query_error = plugin.call_error(
        "execute_query",
        json!({ "params": connection_params(), "query": "SELECT 1/0; SELECT 2" }),
    );
    assert!(
        query_error.starts_with("SQL Server error 8134:"),
        "{query_error}"
    );

    let update_error = plugin.call_error(
        "update_record",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA, "table": "runtime_errors",
            "pk_map": { "id": 1 }, "col_name": "value", "new_val": -1
        }),
    );
    assert!(
        update_error.starts_with("SQL Server error 547:"),
        "{update_error}"
    );

    let insert_error = plugin.call_error(
        "insert_record",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA, "table": "runtime_errors",
            "data": { "id": 2, "value": -1 }
        }),
    );
    assert!(
        insert_error.starts_with("SQL Server error 547:"),
        "{insert_error}"
    );

    // The same shape must stay quiet when nothing fails.
    let updated = plugin.call_ok(
        "update_record",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA, "table": "runtime_errors",
            "pk_map": { "id": 1 }, "col_name": "value", "new_val": 5
        }),
    );
    assert_eq!(updated, json!(1));
    let rows = plugin.execute(format!(
        "SELECT id, value FROM [{TEST_SCHEMA}].[runtime_errors] ORDER BY id"
    ));
    assert_eq!(rows["rows"], json!([[1, 5]]));
}

#[test]
fn connection_authentication_and_tls_errors_are_actionable_and_redacted() {
    let mut plugin = Plugin::with_scratch_database();
    let valid = connection_params();
    let username = valid["username"].as_str().expect("username");
    let password = valid["password"].as_str().expect("password");
    let host = valid["host"].as_str().expect("host");
    let port = valid["port"].as_u64().expect("port");
    let database = valid["database"].as_str().expect("database");

    let connection_secret = "Ss043!ConnectionSecret9";
    let failed_connection_string = format!(
        "sqlserver://{}:{}@{}:1/{}?Encrypt=true&TrustServerCertificate=true",
        url_encode_component(username),
        url_encode_component(connection_secret),
        host,
        url_encode_component(database),
    );
    let connection_error = plugin.call_error(
        "test_connection",
        json!({
            "params": {
                "connection_string": failed_connection_string,
                "connection_id": "ss043-connection-recovery"
            }
        }),
    );
    assert!(
        connection_error.contains("SQL Server connection failure"),
        "{connection_error}"
    );
    assert!(!connection_error.contains(connection_secret));
    assert!(!connection_error.contains(password));
    assert!(!connection_error.contains(&failed_connection_string));

    let mut recovered_connection = valid.clone();
    recovered_connection["connection_id"] = json!("ss043-connection-recovery");
    assert_eq!(
        plugin.call_ok("test_connection", json!({ "params": recovered_connection })),
        json!({ "success": true })
    );

    let authentication_secret = "Ss043!WrongPassword9";
    let failed_auth_string = format!(
        "sqlserver://{}:{}@{}:{}/{}?Encrypt=true&TrustServerCertificate=true",
        url_encode_component(username),
        url_encode_component(authentication_secret),
        host,
        port,
        url_encode_component(database),
    );
    let authentication_error = plugin.call_error(
        "test_connection",
        json!({
            "params": {
                "connection_string": failed_auth_string,
                "connection_id": "ss043-auth-recovery"
            }
        }),
    );
    assert!(
        authentication_error.starts_with("SQL Server error 18456:"),
        "{authentication_error}"
    );
    assert!(
        authentication_error.contains("authentication failure"),
        "{authentication_error}"
    );
    assert!(!authentication_error.contains(authentication_secret));
    assert!(!authentication_error.contains(password));
    assert!(!authentication_error.contains(&failed_auth_string));

    let mut recovered_auth = valid.clone();
    recovered_auth["connection_id"] = json!("ss043-auth-recovery");
    assert_eq!(
        plugin.call_ok("test_connection", json!({ "params": recovered_auth })),
        json!({ "success": true })
    );

    let mut verify_full = valid;
    verify_full["connection_id"] = json!("ss043-tls");
    verify_full["ssl_mode"] = json!("verify-full");
    let tls_error = plugin.call_error("test_connection", json!({ "params": verify_full }));
    assert!(
        tls_error.contains("SQL Server TLS negotiation failure"),
        "{tls_error}"
    );
    assert!(tls_error.contains("ssl_mode 'verify-full'"), "{tls_error}");
    assert!(tls_error.contains("ssl_mode 'require'"), "{tls_error}");

    // A setup failure has no physical session to recycle, but it must not
    // poison healthy pools in the same plugin process.
    let after_tls = plugin.execute("SELECT CAST(1 AS INT) AS connection_ok");
    assert_eq!(after_tls["rows"], json!([[1]]));
}

#[test]
fn permission_denial_keeps_number_and_pool_recovers() {
    const LOGIN: &str = "ss043_denied_login";
    const USER: &str = "ss043_denied_user";
    const PASSWORD: &str = "Ss043!DeniedPassword9";

    let mut plugin = Plugin::with_scratch_database();
    plugin.execute(format!(
        "IF DATABASE_PRINCIPAL_ID(N'{USER}') IS NOT NULL DROP USER [{USER}]; \
         IF SUSER_ID(N'{LOGIN}') IS NOT NULL DROP LOGIN [{LOGIN}]; \
         DROP TABLE IF EXISTS [{TEST_SCHEMA}].[permission_error]; \
         CREATE TABLE [{TEST_SCHEMA}].[permission_error] (id INT PRIMARY KEY); \
         CREATE LOGIN [{LOGIN}] WITH PASSWORD = N'{PASSWORD}', CHECK_POLICY = OFF; \
         CREATE USER [{USER}] FOR LOGIN [{LOGIN}]; \
         DENY SELECT ON OBJECT::[{TEST_SCHEMA}].[permission_error] TO [{USER}]"
    ));

    let mut denied_params = connection_params();
    denied_params["username"] = json!(LOGIN);
    denied_params["password"] = json!(PASSWORD);
    denied_params["connection_id"] = json!("ss043-permission");
    let permission_error = plugin.call_error(
        "execute_query",
        json!({
            "params": denied_params,
            "query": format!("SELECT id FROM [{TEST_SCHEMA}].[permission_error]")
        }),
    );
    assert!(
        permission_error.starts_with("SQL Server error 229:"),
        "{permission_error}"
    );
    assert!(
        permission_error.contains("permission denial"),
        "{permission_error}"
    );
    assert!(!permission_error.contains(PASSWORD));
    let recovered = plugin.execute_with(&denied_params, "SELECT CAST(1 AS INT) AS connection_ok");
    assert_eq!(recovered["rows"], json!([[1]]));

    plugin.call_ok("shutdown", json!({}));
    plugin.execute(format!(
        "DROP TABLE IF EXISTS [{TEST_SCHEMA}].[permission_error]; \
         IF DATABASE_PRINCIPAL_ID(N'{USER}') IS NOT NULL DROP USER [{USER}]; \
         IF SUSER_ID(N'{LOGIN}') IS NOT NULL DROP LOGIN [{LOGIN}]"
    ));
}

#[test]
fn timeout_is_named_and_pool_replaces_the_cancelled_session() {
    let mut plugin = Plugin::with_scratch_database();
    plugin.call_ok(
        "initialize",
        json!({ "settings": { "query_timeout_seconds": 1 } }),
    );
    let mut params = connection_params();
    params["connection_id"] = json!("ss043-timeout");

    let timeout_error = plugin.call_error(
        "execute_query",
        json!({
            "params": params,
            "query": "WAITFOR DELAY '00:00:03'; SELECT CAST(1 AS INT) AS too_late"
        }),
    );
    assert!(
        timeout_error.contains("SQL Server timeout"),
        "{timeout_error}"
    );
    let recovered = plugin.execute_with(&params, "SELECT CAST(1 AS INT) AS connection_ok");
    assert_eq!(recovered["rows"], json!([[1]]));
}

#[test]
fn recycle_restores_read_committed_on_the_same_session() {
    let mut plugin = Plugin::with_scratch_database();
    let before = plugin.execute(
        "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; \
         SELECT @@SPID, transaction_isolation_level FROM sys.dm_exec_sessions WHERE session_id = @@SPID",
    );
    let session_id = before["rows"][0][0].as_i64().expect("session id");
    assert_eq!(before["rows"], json!([[session_id, 4]]));
    let after = plugin.execute(
        "SELECT @@SPID, transaction_isolation_level FROM sys.dm_exec_sessions WHERE session_id = @@SPID",
    );
    assert_eq!(after["rows"], json!([[session_id, 2]]));
}

#[test]
fn recycle_clears_identity_showplan_transaction_and_temp_table_state() {
    let mut plugin = Plugin::with_scratch_database();
    plugin.reset_table(
        "recycle_identity_first",
        "id INT IDENTITY(1,1) PRIMARY KEY, value INT NOT NULL",
    );
    plugin.reset_table(
        "recycle_identity_second",
        "id INT IDENTITY(1,1) PRIMARY KEY, value INT NOT NULL",
    );
    let mut params = connection_params();
    params["connection_id"] = json!("ss043-session-state");
    let before = plugin.execute_with(&params, "SELECT @@SPID AS session_id");
    let session_id = before["rows"][0][0].as_i64().expect("session id");

    // Leave identity and temp-table state deliberately active after a
    // successful RPC. The next checkout must run the manager's reset on the
    // same physical session.
    plugin.execute_with(
        &params,
        format!(
            "SET IDENTITY_INSERT [{TEST_SCHEMA}].[recycle_identity_first] ON; \
             CREATE TABLE #ss043_temp (id INT)"
        ),
    );
    let reset_state = plugin.execute_with(
        &params,
        "SELECT @@SPID AS session_id, @@TRANCOUNT AS transaction_count, \
         CASE WHEN OBJECT_ID('tempdb..#ss043_temp') IS NULL THEN 0 ELSE 1 END AS temp_exists",
    );
    assert_eq!(reset_state["rows"], json!([[session_id, 0, 0]]));
    let identity_recovered = plugin.call_ok(
        "insert_record",
        json!({
            "params": params, "schema": TEST_SCHEMA, "table": "recycle_identity_second",
            "data": { "id": 43, "value": 1 }
        }),
    );
    assert_eq!(identity_recovered, json!(1));

    plugin.execute_with(&params, "SET SHOWPLAN_XML ON");
    let reset_showplan = plugin.execute_with(
        &params,
        "SELECT @@SPID AS session_id, CAST(1 AS INT) AS connection_ok",
    );
    assert_eq!(reset_showplan["rows"], json!([[session_id, 1]]));

    // Open transactions are discarded without issuing commands into their
    // session. Closing the socket rolls back and drops local temp objects.
    plugin.execute_with(
        &params,
        "BEGIN TRANSACTION; CREATE TABLE #ss043_open_transaction_temp (id INT)",
    );
    let reset_transaction = plugin.execute_with(
        &params,
        "SELECT @@TRANCOUNT AS transaction_count, \
         CASE WHEN OBJECT_ID('tempdb..#ss043_open_transaction_temp') IS NULL THEN 0 ELSE 1 END AS temp_exists",
    );
    assert_eq!(reset_transaction["rows"], json!([[0, 0]]));

    // Server errors are conservatively discarded because an error token can
    // leave unread protocol state. Replacement must still be immediate and
    // must roll back the transaction and remove its temp table.
    let identity_error = plugin.call_error(
        "execute_query",
        json!({
            "params": params,
            "query": format!(
                "SET IDENTITY_INSERT [{TEST_SCHEMA}].[recycle_identity_first] ON; \
                 THROW 50043, 'identity cleanup fixture', 1"
            )
        }),
    );
    assert!(identity_error.starts_with("SQL Server error 50043:"));
    let after_identity_error = plugin.call_ok(
        "insert_record",
        json!({
            "params": params, "schema": TEST_SCHEMA, "table": "recycle_identity_second",
            "data": { "id": 44, "value": 1 }
        }),
    );
    assert_eq!(after_identity_error, json!(1));

    let state_error = plugin.call_error(
        "execute_query",
        json!({
            "params": params,
            "query": "BEGIN TRANSACTION; CREATE TABLE #ss043_error_temp (id INT); SELECT 1 / 0"
        }),
    );
    assert!(
        state_error.starts_with("SQL Server error 8134:"),
        "{state_error}"
    );
    let state = plugin.execute_with(
        &params,
        "SELECT @@TRANCOUNT AS transaction_count, \
         CASE WHEN OBJECT_ID('tempdb..#ss043_error_temp') IS NULL THEN 0 ELSE 1 END AS temp_exists",
    );
    assert_eq!(state["rows"], json!([[0, 0]]));

    let showplan_error = plugin.call_error(
        "explain_query",
        json!({
            "params": params,
            "query": "SELECT missing_column FROM definitely_missing_table",
            "analyze": false
        }),
    );
    assert!(
        showplan_error.starts_with("SQL Server error 208:"),
        "{showplan_error}"
    );
    let after_showplan = plugin.execute_with(&params, "SELECT CAST(1 AS INT) AS connection_ok");
    assert_eq!(after_showplan["rows"], json!([[1]]));
}

#[test]
fn deadlock_victim_is_named_and_its_pool_recovers() {
    let mut plugin = Plugin::with_scratch_database();
    plugin.reset_table("deadlock_error", "id INT PRIMARY KEY, value INT NOT NULL");
    plugin.execute(format!(
        "INSERT INTO [{TEST_SCHEMA}].[deadlock_error] VALUES (1, 0), (2, 0)"
    ));

    let mut params_a = connection_params();
    params_a["connection_id"] = json!("ss043-deadlock-a");
    let mut params_b = connection_params();
    params_b["connection_id"] = json!("ss043-deadlock-b");
    let query_a = format!(
        "SET DEADLOCK_PRIORITY LOW; BEGIN TRANSACTION; \
         UPDATE [{TEST_SCHEMA}].[deadlock_error] SET value = value + 1 WHERE id = 1; \
         WAITFOR DELAY '00:00:01'; \
         UPDATE [{TEST_SCHEMA}].[deadlock_error] SET value = value + 1 WHERE id = 2; COMMIT"
    );
    let query_b = format!(
        "BEGIN TRANSACTION; \
         UPDATE [{TEST_SCHEMA}].[deadlock_error] SET value = value + 1 WHERE id = 2; \
         WAITFOR DELAY '00:00:01'; \
         UPDATE [{TEST_SCHEMA}].[deadlock_error] SET value = value + 1 WHERE id = 1; COMMIT"
    );
    let id_a = plugin.send(
        "execute_query",
        json!({ "params": params_a, "query": query_a }),
    );
    let id_b = plugin.send(
        "execute_query",
        json!({ "params": params_b, "query": query_b }),
    );
    let first = plugin.read_response();
    let second = plugin.read_response();
    let responses = [first, second];
    let (victim_id, deadlock_error) = responses
        .iter()
        .find_map(|response| {
            let message = response["error"]["message"].as_str()?;
            message
                .starts_with("SQL Server error 1205:")
                .then(|| (response["id"].as_u64().expect("response id"), message))
        })
        .expect("one concurrent transaction must be the deadlock victim");
    assert!(
        deadlock_error.starts_with("SQL Server error 1205:"),
        "{deadlock_error}"
    );
    assert!(
        deadlock_error.contains("deadlock victim"),
        "{deadlock_error}"
    );
    assert_eq!(responses.len(), 2);

    let victim_params = if victim_id == id_a {
        &params_a
    } else {
        &params_b
    };
    assert!(victim_id == id_a || victim_id == id_b);
    let recovered = plugin.execute_with(
        victim_params,
        "SELECT @@TRANCOUNT AS transaction_count, CAST(1 AS INT) AS connection_ok",
    );
    assert_eq!(recovered["rows"], json!([[0, 1]]));
}

#[test]
fn killed_pooled_connection_is_detected_and_replaced() {
    let mut plugin = Plugin::with_scratch_database();
    let mut victim_params = connection_params();
    victim_params["connection_id"] = json!("ss043-killed-victim");
    let mut killer_params = connection_params();
    killer_params["connection_id"] = json!("ss043-killer");

    let before = plugin.execute_with(&victim_params, "SELECT @@SPID AS session_id");
    let killed_session = before["rows"][0][0].as_i64().expect("session id");
    plugin.execute_with(&killer_params, format!("KILL {killed_session}"));

    let after = plugin.execute_with(
        &victim_params,
        "SELECT @@SPID AS session_id, @@TRANCOUNT AS transaction_count, \
         CAST(1 AS INT) AS connection_ok",
    );
    assert_eq!(after["rows"][0][1], json!(0));
    assert_eq!(after["rows"][0][2], json!(1));
}

#[test]
fn explain_query_returns_raw_showplan_xml_for_estimate_and_analyze() {
    let mut plugin = Plugin::with_scratch_database();
    plugin.reset_table("explain", "id INT PRIMARY KEY, value INT NOT NULL");
    plugin.execute(format!(
        "INSERT INTO [{TEST_SCHEMA}].[explain] VALUES (1, 10), (2, 20)"
    ));
    let query = format!("SELECT value FROM [{TEST_SCHEMA}].[explain] WHERE id = 1");

    for analyze in [false, true] {
        let raw = plugin.call_ok(
            "explain_query",
            json!({
                "params": connection_params(),
                "query": query,
                "analyze": analyze
            }),
        );
        let object = raw
            .as_object()
            .expect("raw EXPLAIN result must be an object");
        assert_eq!(object.len(), 4, "raw EXPLAIN shape changed: {raw}");
        assert_eq!(raw["engine"], "sqlserver");
        assert_eq!(raw["format"], "sqlserver-showplan-xml");
        assert_eq!(raw["original_query"], query);

        let payload = raw["payload"]
            .as_str()
            .expect("raw EXPLAIN payload must be a SHOWPLAN XML string");
        assert!(
            payload.trim_start().starts_with("<ShowPlanXML ")
                && payload.trim_end().ends_with("</ShowPlanXML>"),
            "analyze={analyze}: {payload}"
        );
    }
}

#[test]
fn blob_png_round_trip_supports_composite_keys_image_and_clean_null_errors() {
    let mut plugin = Plugin::with_scratch_database();
    plugin.reset_table(
        "blob_round_trip",
        "tenant_id INT NOT NULL, record_id INT NOT NULL, \
         png VARBINARY(MAX) NOT NULL, legacy IMAGE NULL, nullable VARBINARY(MAX) NULL, \
         version ROWVERSION, PRIMARY KEY (tenant_id, record_id)",
    );
    let png = base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
        .expect("valid PNG fixture");
    let png_hex: String = png.iter().map(|byte| format!("{byte:02X}")).collect();
    plugin.execute(format!(
        "INSERT INTO [{TEST_SCHEMA}].[blob_round_trip] \
         (tenant_id, record_id, png, legacy, nullable) \
         VALUES (7, 9, 0x{png_hex}, 0x{png_hex}, NULL)"
    ));
    let row = json!({ "tenant_id": 7, "record_id": 9 });

    let wire = plugin.call_ok(
        "fetch_blob_as_data_url",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA,
            "table": "blob_round_trip", "col_name": "png", "pk_map": row,
            "max_blob_size": png.len()
        }),
    );
    assert_eq!(
        wire,
        json!(format!(
            "BLOB:{}:image/png:{}",
            png.len(),
            base64::engine::general_purpose::STANDARD.encode(&png)
        ))
    );

    let legacy_wire = plugin.call_ok(
        "fetch_blob_as_data_url",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA,
            "table": "blob_round_trip", "col_name": "legacy", "pk_map": row,
            "max_blob_size": png.len()
        }),
    );
    assert!(legacy_wire
        .as_str()
        .expect("IMAGE preview wire string")
        .starts_with(&format!("BLOB:{}:image/png:", png.len())));

    let export_path = std::env::temp_dir().join(format!(
        "tabularis-sqlserver-ss012-png-{}.png",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&export_path);
    assert_eq!(
        plugin.call_ok(
            "save_blob_to_file",
            json!({
                "params": connection_params(), "schema": TEST_SCHEMA,
                "table": "blob_round_trip", "col_name": "png", "pk_map": row,
                "file_path": export_path.to_string_lossy()
            }),
        ),
        Value::Null
    );
    assert_eq!(std::fs::read(&export_path).expect("exported PNG"), png);
    std::fs::remove_file(&export_path).expect("remove exported PNG");

    let null_path = std::env::temp_dir().join(format!(
        "tabularis-sqlserver-ss012-null-{}.bin",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&null_path);
    let null_error = plugin.call_error(
        "save_blob_to_file",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA,
            "table": "blob_round_trip", "col_name": "nullable", "pk_map": row,
            "file_path": null_path.to_string_lossy()
        }),
    );
    assert!(null_error.contains("NULL"), "{null_error}");
    assert!(!null_path.exists(), "NULL must not create a zero-byte file");

    let rowversion_error = plugin.call_error(
        "fetch_blob_as_data_url",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA,
            "table": "blob_round_trip", "col_name": "version", "pk_map": row,
            "max_blob_size": 8
        }),
    );
    assert!(rowversion_error.contains("concurrency token"));
}

#[test]
fn varbinary_max_preview_ceiling_rejects_before_encoding_but_export_still_works() {
    let mut plugin = Plugin::with_scratch_database();
    plugin.reset_table(
        "blob_ceiling",
        "id INT PRIMARY KEY, payload VARBINARY(MAX) NOT NULL",
    );
    plugin.execute(format!(
        "INSERT INTO [{TEST_SCHEMA}].[blob_ceiling] (id, payload) \
         VALUES (1, CONVERT(VARBINARY(MAX), REPLICATE(CAST('x' AS VARCHAR(MAX)), 4096)))"
    ));

    let error = plugin.call_error(
        "fetch_blob_as_data_url",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA,
            "table": "blob_ceiling", "col_name": "payload", "pk_map": { "id": 1 },
            "max_blob_size": 1024
        }),
    );
    assert!(error.contains("4096 bytes"), "{error}");
    assert!(error.contains("max_blob_size of 1024 bytes"), "{error}");

    let export_path = std::env::temp_dir().join(format!(
        "tabularis-sqlserver-ss012-large-{}.bin",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&export_path);
    plugin.call_ok(
        "save_blob_to_file",
        json!({
            "params": connection_params(), "schema": TEST_SCHEMA,
            "table": "blob_ceiling", "col_name": "payload", "pk_map": { "id": 1 },
            "file_path": export_path.to_string_lossy()
        }),
    );
    assert_eq!(
        std::fs::metadata(&export_path)
            .expect("exported large VARBINARY(MAX)")
            .len(),
        4096
    );
    std::fs::remove_file(export_path).expect("remove large BLOB export");
}

#[test]
fn startup_script_runs_on_pooled_connections() {
    let mut plugin = Plugin::with_scratch_database();
    let mut params = connection_params();
    params["connection_id"] = json!("ss003-startup-script");
    params["startup_script"] = json!("SET DATEFIRST 3");

    plugin.call_ok("test_connection", json!({ "params": params }));
    let result = plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "SELECT @@DATEFIRST AS date_first" }),
    );
    assert_eq!(result["rows"], json!([[3]]));
}

#[test]
fn connection_string_only_connects_for_url_and_keyword_syntaxes() {
    let mut plugin = Plugin::with_scratch_database();
    let params = connection_params();
    let username = params["username"].as_str().expect("username");
    let password = params["password"].as_str().expect("password");
    let host = params["host"].as_str().expect("host");
    let port = params["port"].as_u64().expect("port");
    let database = params["database"].as_str().expect("database");

    let url = format!(
        "sqlserver://{}:{}@{}:{}/{}?Encrypt=true&TrustServerCertificate=true",
        url_encode_component(username),
        url_encode_component(password),
        host,
        port,
        url_encode_component(database),
    );
    let keyword = format!(
        "Server=tcp:{host},{port};Database={};User Id={};Password={};Encrypt=true;TrustServerCertificate=true;",
        brace_connection_value(database),
        brace_connection_value(username),
        brace_connection_value(password),
    );

    for (syntax, connection_string) in [("URL", url), ("keyword", keyword)] {
        let result = plugin.call_ok(
            "test_connection",
            json!({ "params": { "connection_string": connection_string } }),
        );
        assert_eq!(result, json!({ "success": true }), "{syntax} syntax");
    }
}

#[test]
fn pool_keys_reuse_identical_and_equivalent_forms_but_separate_databases() {
    let mut plugin = Plugin::with_scratch_database();

    let identical = connection_params_for(&test_database(), "ss045-identical");
    let first = plugin.execute_with(&identical, "SELECT @@SPID AS session_id");
    let second = plugin.execute_with(&identical, "SELECT @@SPID AS session_id");
    assert_eq!(first["rows"][0][0], second["rows"][0][0]);

    let master = connection_params_for("master", "ss045-database-key");
    let selected = connection_params_for(&test_database(), "ss045-database-key");
    let master_session = plugin.execute_with(&master, "SELECT @@SPID AS session_id");
    let selected_session = plugin.execute_with(&selected, "SELECT @@SPID AS session_id");
    assert_ne!(master_session["rows"][0][0], selected_session["rows"][0][0]);

    let mut discrete = connection_params();
    discrete
        .as_object_mut()
        .expect("connection params object")
        .remove("connection_id");
    let username = discrete["username"].as_str().expect("username");
    let password = discrete["password"].as_str().expect("password");
    let host = discrete["host"].as_str().expect("host");
    let port = discrete["port"].as_u64().expect("port");
    let database = discrete["database"].as_str().expect("database");
    let connection_string = format!(
        "sqlserver://{}:{}@{}:{}/{}?Encrypt=true&TrustServerCertificate=true",
        url_encode_component(username),
        url_encode_component(password),
        host,
        port,
        url_encode_component(database),
    );
    let from_discrete = plugin.execute_with(&discrete, "SELECT @@SPID AS session_id");
    let from_string = plugin.execute_with(
        &json!({ "connection_string": connection_string }),
        "SELECT @@SPID AS session_id",
    );
    assert_eq!(from_discrete["rows"][0][0], from_string["rows"][0][0]);
}

#[test]
fn database_user_lifecycle_privilege_diff_roles_and_ownership_guard() {
    const LOGIN: &str = "ss014_login";
    const USER: &str = "ss014_user";
    const ROLE: &str = "ss014_role";
    const OWNED_SCHEMA: &str = "ss014_owned";
    const PASSWORD_1: &str = "Ss014!InitialPass9";
    const PASSWORD_2: &str = "Ss014!ChangedPass9";

    let mut plugin = Plugin::with_scratch_database();
    plugin.execute(format!(
        "IF SCHEMA_ID(N'{OWNED_SCHEMA}') IS NOT NULL BEGIN \
             ALTER AUTHORIZATION ON SCHEMA::[{OWNED_SCHEMA}] TO [dbo]; \
             DROP SCHEMA [{OWNED_SCHEMA}]; \
         END; \
         IF DATABASE_PRINCIPAL_ID(N'{ROLE}') IS NOT NULL \
            AND DATABASE_PRINCIPAL_ID(N'{USER}') IS NOT NULL \
             ALTER ROLE [{ROLE}] DROP MEMBER [{USER}]; \
         IF DATABASE_PRINCIPAL_ID(N'{USER}') IS NOT NULL DROP USER [{USER}]; \
         IF DATABASE_PRINCIPAL_ID(N'{ROLE}') IS NOT NULL DROP ROLE [{ROLE}]; \
         IF SUSER_ID(N'{LOGIN}') IS NOT NULL DROP LOGIN [{LOGIN}]; \
         DROP TABLE IF EXISTS [{TEST_SCHEMA}].[ss014_permissions]; \
         CREATE TABLE [{TEST_SCHEMA}].[ss014_permissions] \
             (id INT PRIMARY KEY, value NVARCHAR(20) NOT NULL)"
    ));

    let catalog = plugin.call_ok("get_db_privilege_catalog", json!({}));
    assert!(catalog["database"]
        .as_array()
        .expect("database catalog")
        .contains(&json!("SELECT")));
    assert!(catalog["global"]
        .as_array()
        .expect("database-only catalog")
        .contains(&json!("SHOWPLAN")));
    assert!(catalog["table"]
        .as_array()
        .expect("object catalog")
        .contains(&json!("UPDATE")));

    plugin.call_ok(
        "create_db_user",
        json!({
            "params": connection_params(), "user": USER, "host": LOGIN,
            "password": PASSWORD_1
        }),
    );
    let users = plugin.call_ok("get_db_users", json!({ "params": connection_params() }));
    assert!(users
        .as_array()
        .expect("users array")
        .iter()
        .any(|account| { account == &json!({ "user": USER, "host": LOGIN, "locked": false }) }));

    plugin.call_ok(
        "set_db_user_password",
        json!({
            "params": connection_params(), "user": USER, "host": LOGIN,
            "password": PASSWORD_2
        }),
    );
    plugin.execute(format!(
        "CREATE ROLE [{ROLE}]; \
         GRANT UPDATE ON OBJECT::[{TEST_SCHEMA}].[ss014_permissions] TO [{ROLE}]; \
         ALTER ROLE [{ROLE}] ADD MEMBER [{USER}]"
    ));
    for (database, table, privileges) in [
        (Value::Null, Value::Null, vec!["SELECT"]),
        (json!(TEST_SCHEMA), Value::Null, vec!["EXECUTE"]),
        (
            json!(TEST_SCHEMA),
            json!("ss014_permissions"),
            vec!["SELECT", "INSERT"],
        ),
    ] {
        let request = json!({
            "params": connection_params(), "user": USER, "host": LOGIN,
            "database": database, "table": table,
            "privileges": privileges, "grant": true
        });
        plugin.call_ok("apply_db_user_privileges", request.clone());
        // Applying an already-satisfied request exercises the server-side diff.
        plugin.call_ok("apply_db_user_privileges", request);
    }

    let parsed = plugin.call_ok(
        "get_db_user_privileges",
        json!({ "params": connection_params(), "user": USER, "host": LOGIN }),
    );
    let object_scope = parsed
        .as_array()
        .expect("grant sets")
        .iter()
        .find(|scope| scope["database"] == TEST_SCHEMA && scope["table"] == "ss014_permissions")
        .expect("direct object grant");
    assert!(object_scope["privileges"]
        .as_array()
        .expect("object privileges")
        .contains(&json!("SELECT")));
    assert!(object_scope["privileges"]
        .as_array()
        .expect("object privileges")
        .contains(&json!("INSERT")));
    assert!(
        !object_scope["privileges"]
            .as_array()
            .expect("object privileges")
            .contains(&json!("UPDATE")),
        "inherited rights must not look direct"
    );

    let raw = plugin.call_ok(
        "get_db_user_grants",
        json!({ "params": connection_params(), "user": USER, "host": LOGIN }),
    );
    let raw = raw.as_array().expect("raw grants");
    assert!(raw.iter().any(|line| line
        .as_str()
        .is_some_and(|line| { line.contains("ROLE MEMBERSHIP") && line.contains(ROLE) })));
    assert!(raw.iter().any(|line| line
        .as_str()
        .is_some_and(|line| { line.contains("INHERITED VIA ROLE") && line.contains("UPDATE") })));

    plugin.call_ok(
        "apply_db_user_privileges",
        json!({
            "params": connection_params(), "user": USER, "host": LOGIN,
            "database": TEST_SCHEMA, "table": "ss014_permissions",
            "privileges": ["SELECT", "INSERT"], "grant": false
        }),
    );
    plugin.execute(format!(
        "DENY DELETE ON OBJECT::[{TEST_SCHEMA}].[ss014_permissions] TO [{USER}]"
    ));
    let deny_error = plugin.call_error(
        "apply_db_user_privileges",
        json!({
            "params": connection_params(), "user": USER, "host": LOGIN,
            "database": TEST_SCHEMA, "table": "ss014_permissions",
            "privileges": ["DELETE"], "grant": true
        }),
    );
    assert!(deny_error.contains("DENY"), "{deny_error}");
    plugin.execute(format!(
        "REVOKE DELETE ON OBJECT::[{TEST_SCHEMA}].[ss014_permissions] FROM [{USER}]"
    ));
    plugin.execute(format!(
        "CREATE SCHEMA [{OWNED_SCHEMA}] AUTHORIZATION [{USER}]"
    ));

    let ownership_error = plugin.call_error(
        "drop_db_user",
        json!({ "params": connection_params(), "user": USER, "host": LOGIN }),
    );
    assert!(
        ownership_error.contains("schema or object"),
        "{ownership_error}"
    );
    assert!(ownership_error.contains("owns"), "{ownership_error}");

    plugin.execute(format!(
        "ALTER AUTHORIZATION ON SCHEMA::[{OWNED_SCHEMA}] TO [dbo]; \
         DROP SCHEMA [{OWNED_SCHEMA}]; \
         ALTER ROLE [{ROLE}] DROP MEMBER [{USER}]; \
         DROP ROLE [{ROLE}]"
    ));
    plugin.call_ok(
        "drop_db_user",
        json!({ "params": connection_params(), "user": USER, "host": LOGIN }),
    );
    let users = plugin.call_ok("get_db_users", json!({ "params": connection_params() }));
    assert!(!users
        .as_array()
        .expect("users array")
        .iter()
        .any(|account| { account["user"] == USER || account["host"] == LOGIN }));
    let login = plugin.execute(format!(
        "SELECT COUNT(*) AS login_count FROM sys.server_principals WHERE name = N'{LOGIN}'"
    ));
    assert_eq!(login["rows"], json!([[0]]));
}

#[test]
fn completed_query_on_open_connection_stays_sleeping_with_null_activity() {
    let mut plugin = Plugin::with_scratch_database();
    let mut idle_params = connection_params();
    idle_params["connection_id"] = json!("ss045-idle-session");
    let mut observer_params = connection_params();
    observer_params["connection_id"] = json!("ss045-observer");

    let spid_result = plugin.execute_with(&idle_params, "SELECT @@SPID AS spid");
    let idle_spid = spid_result["rows"][0][0]
        .as_i64()
        .expect("idle session SPID")
        .to_string();

    let sessions = plugin.call_ok("list_server_sessions", json!({ "params": observer_params }));
    let idle_row = sessions
        .as_array()
        .expect("sessions array")
        .iter()
        .find(|row| row["id"] == idle_spid)
        .expect("sleeping open connection must remain visible in unfiltered list");

    assert_eq!(idle_row["state"], json!("sleeping"));
    assert_eq!(
        idle_row["command"],
        Value::Null,
        "completed query on sleeping session must not populate command: {idle_row}"
    );
    assert_eq!(
        idle_row["query"],
        Value::Null,
        "completed query on sleeping session must not populate query: {idle_row}"
    );
}

#[test]
fn blocked_update_waits_respect_server_visibility_permissions() {
    const LOGIN: &str = "ss045_restricted_login";
    const USER: &str = "ss045_restricted_user";
    const PASSWORD: &str = "Ss045!Restricted9";

    let mut plugin = Plugin::with_scratch_database();
    plugin.execute(format!(
        "IF DATABASE_PRINCIPAL_ID(N'{USER}') IS NOT NULL DROP USER [{USER}]; \
         IF SUSER_ID(N'{LOGIN}') IS NOT NULL DROP LOGIN [{LOGIN}];"
    ));
    plugin.reset_table(
        "ss045_lock_target",
        "id INT PRIMARY KEY, value INT NOT NULL",
    );
    plugin.execute(format!(
        "INSERT INTO [{TEST_SCHEMA}].[ss045_lock_target] VALUES (1, 0)"
    ));
    plugin.call_ok(
        "create_db_user",
        json!({
            "params": connection_params(),
            "user": USER,
            "host": LOGIN,
            "password": PASSWORD
        }),
    );

    let mut blocker_params = connection_params();
    blocker_params["connection_id"] = json!("ss045-blocker");
    let mut waiter_params = connection_params();
    waiter_params["connection_id"] = json!("ss045-waiter");
    let mut observer_admin = connection_params();
    observer_admin["connection_id"] = json!("ss045-admin-observer");
    let mut observer_restricted = connection_params();
    observer_restricted["connection_id"] = json!("ss045-restricted-observer");
    observer_restricted["username"] = json!(LOGIN);
    observer_restricted["password"] = json!(PASSWORD);

    // Separate plugin instances keep the blocking and waiting requests in flight
    // concurrently while the main plugin observes waits and permissions.
    let mut blocker_plugin = Plugin::spawn();
    let blocker_spid = blocker_plugin.execute_with(&blocker_params, "SELECT @@SPID")["rows"][0][0]
        .as_i64()
        .expect("blocker SPID")
        .to_string();
    let mut waiter_plugin = Plugin::spawn();
    let waiter_spid = waiter_plugin.execute_with(&waiter_params, "SELECT @@SPID")["rows"][0][0]
        .as_i64()
        .expect("waiter SPID")
        .to_string();

    let _blocker_req = blocker_plugin.send(
        "execute_query",
        json!({
            "params": blocker_params,
            "query": format!(
                "BEGIN TRANSACTION; \
                 UPDATE [{TEST_SCHEMA}].[ss045_lock_target] SET value = 1 WHERE id = 1; \
                 WAITFOR DELAY '00:00:15'; \
                 ROLLBACK"
            )
        }),
    );
    std::thread::sleep(std::time::Duration::from_millis(500));

    let _waiter_req = waiter_plugin.send(
        "execute_query",
        json!({
            "params": waiter_params,
            "query": format!(
                "UPDATE [{TEST_SCHEMA}].[ss045_lock_target] SET value = 2 WHERE id = 1"
            )
        }),
    );

    // Wait until the admin observer sees the blocking edge.
    let mut saw_edge = false;
    for _ in 0..20 {
        let admin_waits = plugin.call_ok(
            "list_server_session_waits",
            json!({ "params": observer_admin }),
        );
        assert_eq!(admin_waits["status"], json!("available"));
        if admin_waits["waits"].as_array().is_some_and(|edges| {
            edges.iter().any(|edge| {
                edge["waiting_session_id"] == waiter_spid
                    && edge["blocking_session_id"] == blocker_spid
            })
        }) {
            saw_edge = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert!(
        saw_edge,
        "admin observer did not see {waiter_spid} blocked by {blocker_spid}"
    );

    // Without server state visibility, the restricted login must report
    // insufficient_privileges rather than silently returning available + [].
    let restricted_before = plugin.call_ok(
        "list_server_session_waits",
        json!({ "params": observer_restricted }),
    );
    assert_eq!(
        restricted_before["status"],
        json!("insufficient_privileges"),
        "restricted login must report insufficient_privileges: {restricted_before}"
    );
    assert_eq!(restricted_before["waits"], json!([]));

    // Grant server performance/state visibility and verify the edge becomes visible.
    plugin.execute_with(
        &connection_params_for("master", "ss045-grant"),
        format!(
            "IF CAST(CAST(SERVERPROPERTY('ProductMajorVersion') AS NVARCHAR(16)) AS INT) >= 16 \
                 GRANT VIEW SERVER PERFORMANCE STATE TO [{LOGIN}]; \
             ELSE \
                 GRANT VIEW SERVER STATE TO [{LOGIN}];"
        ),
    );
    let restricted_after = plugin.call_ok(
        "list_server_session_waits",
        json!({ "params": observer_restricted }),
    );
    assert_eq!(
        restricted_after["status"],
        json!("available"),
        "restricted login after grant must report available: {restricted_after}"
    );
    assert!(
        restricted_after["waits"].as_array().is_some_and(|edges| {
            edges.iter().any(|edge| {
                edge["waiting_session_id"] == waiter_spid
                    && edge["blocking_session_id"] == blocker_spid
            })
        }),
        "restricted login after grant must see the blocking edge: {restricted_after}"
    );

    // Clean up waiter, blocker, and disposable login.
    plugin.call_ok(
        "terminate_server_session",
        json!({ "params": observer_admin, "session_id": waiter_spid }),
    );
    plugin.call_ok(
        "terminate_server_session",
        json!({ "params": observer_admin, "session_id": blocker_spid }),
    );
    let _ = waiter_plugin.read_response();
    let _ = blocker_plugin.read_response();
    plugin.call_ok("shutdown", json!({}));
    plugin.call_ok(
        "drop_db_user",
        json!({ "params": connection_params(), "user": USER, "host": LOGIN }),
    );
}
