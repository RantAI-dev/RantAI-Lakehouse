-- SRC-50 (docs/superpowers/plans/2026-12-07-src-50-signed-out-oauth-connector.md,
-- decision 2): one more word for why an attempt failed, `not_signed_in`.
--
-- ── Why ───────────────────────────────────────────────────────────────
--
-- QA `LH-SRC-12-06` signed an OAuth authorization-code connector out and ran
-- it: the run failed as `sign_in_refused` ("the source refused the sign-in")
-- and the console told the person the provider refused the connector. The
-- provider refused nothing; there was no refresh token to send. A run that
-- finds no stored refresh token now says so, in its own class, and the
-- console no longer blames the provider. The Rust side is
-- `connector_run::ErrorClass::NotSignedIn` (fixed text, not retried), the
-- Python side `ingest_errors` (`ERROR_CLASSES`).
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
        'not_signed_in'));
