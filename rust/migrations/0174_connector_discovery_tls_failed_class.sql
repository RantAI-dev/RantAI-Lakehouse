-- SRC-49 (docs/superpowers/plans/2026-12-16-group-c-qa-findings.md, decision 8
-- part 3): one more word for why a discovery request failed, `tls_failed`.
--
-- ── Why ───────────────────────────────────────────────────────────────
--
-- QA `TC-1712`: for one SQL Server TLS failure the connection test said
-- "TLS error" and table discovery said "The source could not be reached". The
-- source was reached; the handshake failed. Discovery now says so, in its own
-- class (`connector_discovery::ErrorClass::TlsFailed`, fixed sentence "The TLS
-- handshake with the source failed."). The Python side is `discover.py`
-- (`ERROR_CLASSES`), the console's is `DiscoveryErrorClass`.
--
-- ── Why DROP+ADD the CHECK ────────────────────────────────────────────
--
-- Postgres cannot extend a CHECK's set in place (see `0043`, `0097`, `0165`).
-- Every value already allowed stays allowed, so no stored row is invalidated.
-- The name is `0075`'s own.
ALTER TABLE connector_discovery DROP CONSTRAINT connector_discovery_class_check;
ALTER TABLE connector_discovery
    ADD CONSTRAINT connector_discovery_class_check
    CHECK (error_class IS NULL OR error_class IN (
        'unreachable', 'sign_in_refused', 'address_refused', 'tls_failed',
        'no_permission', 'timeout', 'too_many_objects', 'not_supported',
        'failed'));
