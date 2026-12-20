# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.1.1] - 2026-12-20

### Changed

- Upgrade to Microsoft's `mssql-rs` and `mssql-tds` 0.5.0 together (#76).
  Use the driver's native column mappings for fixed-width types and keep
  explicit NTLM credentials available through the TDS client context.
  Discard pooled connections after cancelled token acquisition.

## [1.1.0] - 2026-12-20

### Added

- Inspect SQL Server sessions, follow blocking chains, and terminate a
  session by its validated SPID (#88). Idle sessions remain visible as
  potential blockers without showing completed queries as active.
- Distinguish missing permissions from an empty list of blocking waits.

### Changed

- Update `uuid` to 1.29.3, `sspi` to 0.24.0, and `rand` to 0.10.5
  (#72, #85, #86).
- Update the EXPLAIN parser's development dependencies to Vitest 5.1.2
  and `@types/node` 26.6.12 (#78, #84).

### Security

- Update `p521` to 0.14.1 and `ecdsa` to 0.17.1 for RUSTSEC-2026-0662 (#88).

## [1.0.3] - 2026-12-08

### Security

- Update serde_json to 1.0.157 to fix three JSON deserialization advisories.
- Update url to 2.5.9 to fix nested URL origin handling.
- Update curve25519-dalek to 5.1.0 for the AVX-512 arithmetic fix.

## [1.0.2] - 2026-11-17

### Changed

- Update `rand` to 0.10 for test secrets and port its call site to the new
  API (#66).
- Update `uuid` to 1.29.2 (#67).
- Accept `@tabularis/explain` 0.3 as a peer of the EXPLAIN parser package
  (#65).

### Security

- Update `rustix` to 1.1.6 for RUSTSEC-2026-0486 (#69, #70).
- Document an audit exception for RUSTSEC-2026-0543: `chrono` is unmaintained
  and has no patched release. `mssql-tiberius-bridge` depends on it
  unconditionally, so it cannot be removed from the plugin alone. Revisit
  when the bridge makes it optional (#68, #70).

## [1.0.1] - 2026-11-10

### Added

- NTLM authentication with `DOMAIN\user` and password on every platform,
  including Linux and macOS (`extra.ntlm`, "Use NTLM" checkbox).

### Changed

- Upgrade Microsoft's `mssql-tiberius-bridge` to 0.3.0 and `mssql-tds` to 0.4.0.
- Update OpenSSL, UUID and the EXPLAIN parser's development dependencies.

### Security

- Document an audit exception for RUSTSEC-2026-0441: `pin-utils` is
  unmaintained and has no patched release. It is pulled in by `sspi` through
  `async-dnssd` on macOS/iOS; the plugin does not use its pinning macros
  directly. Revisit the exception when those upstream dependencies migrate.
  The transitive maintenance risk remains accepted (#63).

## [1.0.0-beta.4] - 2026-10-25

### Changed

- Upgrade Microsoft's `mssql-tiberius-bridge` and `mssql-tds` to 0.2.0 (#38).
- Update Tokio, UUID, serde_json and the EXPLAIN package's development tools.
- Declare the stable plugin id and display name in the registry manifest (#43).

### Fixed

- Correct LOGIN7 Unicode field lengths through the protocol upgrade, allowing
  non-ASCII login names and passwords (#51).
- Support explicit transaction batches, including minimal `BEGIN TRANSACTION;
  COMMIT TRANSACTION;`, through the protocol upgrade (#44).
- Preserve SQL Server runtime errors followed by result sets (#37, #39).
- Read triggers and metadata on databases below compatibility level 110 (#34).
- Explicitly include Node types when checking EXPLAIN tests with Vitest 5.

### Tests

- Add live JSON-RPC regressions for committed transaction batches and Unicode
  authentication across `disable`, `preferred` and `require` TLS modes.

## [1.0.0-beta.3] - 2026-09-29

### Added

- Opt-in `get_table_query_template` RPC for driver-owned SELECT, UPDATE and
  DELETE previews, with SQL Server `TOP`, schema qualification and identifier
  quoting (#26).
- Live SQL Server regression coverage and a reusable desktop fixture for
  escaped identifiers, unique UPDATE placeholders and guarded writes.

### Changed

- Require Tabularis `0.25.1-5` or newer so this release's Generate SQL fix is
  paired with the host extension from Tabularis PR #818. The optional RPC is
  backward-compatible, but this release intentionally gates installation on
  a host that implements the complete fix.

### Fixed

- Preserve explicit outer `TOP` and `OFFSET/FETCH` limits instead of adding
  incompatible automatic pagination (#26). Limits inside CTEs and subqueries
  still allow pagination of the outer query.

## [1.0.0-beta.2] - 2026-09-21

### Added

- Windows/Kerberos integrated authentication via SSPI/GSSAPI, enabled through
  the plugin's Windows Authentication checkbox or `Integrated Security=True` /
  `Trusted_Connection=True` connection-string options (#25, thanks @egertaia).
- SQL Server table and column comments from extended properties (#24).

### Changed

- Raised the minimum Tabularis version to `0.24.1-2`, first shipped in
  `nightly-20260918-992d969`, for credential-field hiding and keychain cleanup.
- Accept `Command Timeout` in connection strings as a client-side no-op;
  query timeouts remain controlled by the plugin settings.

### Fixed

- Synchronize credential-field visibility when reopening a saved integrated
  authentication connection, not only when toggling the checkbox.
- Separate SQL and integrated authentication in connection-pool cache keys.
- Reject username/password credentials combined with integrated authentication.

## [1.0.0-beta.1] - 2026-09-03

### Breaking

- Visual EXPLAIN now returns raw `sqlserver-showplan-xml` for the plugin-owned
  TypeScript parser instead of parsing SHOWPLAN in the Rust process. This
  requires Tabularis 0.23.0 or later, the first intended runtime with raw
  plugin EXPLAIN output and plugin parser-bundle loading.

### Changed

- Replaced the `tiberius` TDS client with Microsoft's `mssql-tds`
  implementation through `mssql-tiberius-bridge`, preserving result-set
  metadata, affected-row reporting, session recovery, pagination, and static
  and runtime execution-plan capture.
- Adopted the `1.0.0-beta.N` prerelease line for the completed driver instead
  of retaining the scaffold's `0.1.0` version. Pull-request
  `prerelease:alpha`, `prerelease:beta`, `prerelease:rc`, and
  `prerelease:stable` labels drive version suggestions.
- Aligned paging with host lookahead semantics, made totals explicitly
  on-demand, and capped each statement at 10,000 retained rows across result
  sets.
- Linux release binaries link OpenSSL statically through the `vendored`
  feature, so the linux-arm64 cross build no longer needs an aarch64
  `libssl-dev` and the linux-x64 binary no longer depends on the runner's
  OpenSSL major version.

### Added

- URL and ADO.NET/ODBC connection strings with deterministic reconciliation
  against discrete connection fields and normalized pool keys.
- Raw BLOB export and bounded MIME-sniffed previews for SQL Server binary
  types, including composite-primary-key lookup and oversized-value guards.
- Manifest-backed initialization settings for pool sizing, connection and
  query timeouts, TDS application identity, certificate trust, and idle pool
  eviction.
- SQL-authenticated login and database-user lifecycle management, privilege
  catalogs, direct and inherited grant reporting, and transactional privilege
  changes.
- Registry-grade manifest metadata, SQL Server branding and screenshots,
  native type mappings, synchronized data-type declarations, and release
  workflows for five desktop platforms.
- A browser-safe SQL Server SHOWPLAN parser built as both the plugin IIFE and
  the `@tabularis/explain-sqlserver` npm package, published from the same
  release tag as the plugin binaries.
- CI checks for formatting, Clippy, unit and live SQL Server 2022 tests,
  manifest and Markdown validation, Conventional Commit pull-request titles,
  version suggestions, dependency updates, RustSec advisories, release
  tag/version agreement, and the TypeScript parser package.
- Host-model conformance fixtures for every implemented RPC and a live type
  matrix for all 37 manifest-advertised SQL Server types.

### Fixed

- Hardened identifier quoting and separated identifier, bound-value and
  explicit raw-SQL boundaries throughout CRUD, DDL, routine, trigger and user
  management.
- Preserved exact numeric, temporal, BLOB, UDT and `SQL_VARIANT` values across
  reads and row edits; concurrency-token types remain read-only.
- Added structured SQL Server error categories, credential redaction and safe
  replacement of timed-out, failed, transactional or dead pooled sessions.
- Reset SHOWPLAN, `IDENTITY_INSERT`, startup-script and temporary-table state
  before pooled session reuse.

### Performance

- Added bounded request and response queues, explicit idle-pool closing and
  regression coverage for pool identity, million-row truncation and concurrent
  responsiveness.

[Unreleased]: https://github.com/TabularisDB/tabularis-sqlserver-plugin/compare/v1.1.1...HEAD
[1.1.1]: https://github.com/TabularisDB/tabularis-sqlserver-plugin/compare/v1.1.0...v1.1.1
[1.1.0]: https://github.com/TabularisDB/tabularis-sqlserver-plugin/compare/v1.0.3...v1.1.0
[1.0.3]: https://github.com/TabularisDB/tabularis-sqlserver-plugin/compare/v1.0.2...v1.0.3
[1.0.2]: https://github.com/TabularisDB/tabularis-sqlserver-plugin/compare/v1.0.1...v1.0.2
[1.0.1]: https://github.com/TabularisDB/tabularis-sqlserver-plugin/compare/v1.0.0-beta.4...v1.0.1
[1.0.0-beta.4]: https://github.com/TabularisDB/tabularis-sqlserver-plugin/compare/v1.0.0-beta.3...v1.0.0-beta.4
[1.0.0-beta.3]: https://github.com/TabularisDB/tabularis-sqlserver-plugin/compare/v1.0.0-beta.2...v1.0.0-beta.3
[1.0.0-beta.2]: https://github.com/TabularisDB/tabularis-sqlserver-plugin/compare/v1.0.0-beta.1...v1.0.0-beta.2
[1.0.0-beta.1]: https://github.com/TabularisDB/tabularis-sqlserver-plugin/releases/tag/v1.0.0-beta.1
