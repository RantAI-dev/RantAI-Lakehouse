-- SRC-82 (docs/superpowers/plans/2026-12-23-src-82-certificate-not-unreachable.md,
-- decision 1): one more word for why an attempt failed, `tls_failed`.
--
-- ── Why ───────────────────────────────────────────────────────────────
--
-- QA `LH-SRC-4-18` and `TC-1690`: an Oracle source whose certificate has
-- another DN, and a SQL Server source dialled by IP whose certificate names a
-- host, were reported as `unreachable` ("The source could not be reached")
-- and retried for 21 minutes. The source was reached; its certificate was
-- refused, and the answer cannot change on a retry. The word is the one
-- discovery already uses (`0174`). The Rust side is
-- `connector_run::ErrorClass::TlsFailed` (fixed text, not retried), the Python
-- side `ingest_errors` (`ERROR_CLASSES`).
--
-- ── Why DROP+ADD the CHECK ────────────────────────────────────────────
--
-- Postgres cannot extend a CHECK's set in place (see `0043`, `0097`). Every
-- value already allowed stays allowed, so no stored row is invalidated. The
-- name is `0072`'s own.
ALTER TABLE connector_run_attempt DROP CONSTRAINT connector_run_attempt_class_check;
ALTER TABLE connector_run_attempt
    ADD CONSTRAINT connector_run_attempt_class_check
    CHECK (error_class IS NULL OR error_class IN (
        'unreachable', 'timeout', 'source_busy', 'api_unreachable',
        'sign_in_refused', 'address_refused', 'unsupported', 'setting_rejected',
        'schema_decision_pending', 'other', 'permission_missing', 'rate_limited',
        'not_signed_in', 'tls_failed'));
